//! Keys, tokens, cloud providers and gateways that a Claude process would
//! take from the environment cagents was started with.
//!
//! In a terminal, Claude Code asks before it uses such a key in place of the
//! plan a home is signed in to. It asks nothing in the mode that chats and
//! status checks run in, and there uses even a key the reader refused, so the
//! work would be charged to a key that nobody chose. A process cagents starts
//! on a home with a sign-in of its own goes without a lone key or token,
//! unless Claude has recorded the reader's approval of the key or the home's
//! own settings send requests to a gateway without a credential for it. A
//! plan's own token bills nothing per use, and stays.
//!
//! An address or a cloud provider is where the reader has requests go, as to
//! a company's gateway. That route is kept, with everything that belongs to
//! it: work sent to the stored sign-in instead would leave it unasked.
//!
//! Only the *names* of variables leave this module, never a value.

use std::{collections::BTreeMap, path::PathBuf};

use serde_json::Value;

#[cfg(any(test, feature = "test-support"))]
pub use super::reset_transport::store_fake_sign_in;
use super::reset_transport::{SignIn, sign_in};
use crate::{
    account::{
        ShellKey,
        claude_settings::{
            ADDRESS, DECIDING, HEADERS, PLAN_TOKEN, carry_a_credential, deciding, own, takes_effect,
        },
        credential_overrides, home_variable,
        shell_route::is_route,
    },
    agent::Provider,
};

const API_KEY: &str = "ANTHROPIC_API_KEY";
/// What the variables of a plan's own token begin with.
const PLAN_PREFIX: &str = "CLAUDE_CODE_OAUTH_";
/// How much of a key's end Claude Code keeps in `customApiKeyResponses` to
/// recognize it by, as seen of 2.1.317, for approved and refused ones alike.
/// Where the record holds something else, no key matches it and the plan is
/// used.
const APPROVED_TAIL: usize = 20;

/// Whether the reader approved `key` in Claude's record of their answers, or
/// `None` where the record isn't one this can read.
fn approved(answers: &Value, key: &str) -> Option<bool> {
    let approved = match answers {
        Value::Null => return Some(false),
        Value::Object(answers) => match answers.get("approved") {
            None | Some(Value::Null) => return Some(false),
            Some(approved) => approved.as_array()?,
        },
        _ => return None,
    };
    let key = key.trim();
    let tail = key
        .char_indices()
        .rev()
        .nth(APPROVED_TAIL - 1)
        .map_or(key, |(start, _)| &key[start..]);
    Some(approved.iter().any(|known| known.as_str() == Some(tail)))
}

/// What becomes of the credentials an environment sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// The process goes without these.
    withheld: Vec<&'static str>,
    /// It keeps these: its only sign-in, one the reader chose, or a route
    /// and what goes with it.
    kept: Vec<&'static str>,
    /// Whether the reader approved the key could not be read.
    unread: bool,
    /// The environment sets this route, for an account that was added for its
    /// own sign-in, and that goes without it.
    added: Option<&'static str>,
}

impl Decision {
    /// The one for an account the reader added, where `route` is in the
    /// environment.
    pub(super) fn of_added(route: &'static str) -> Self {
        Self {
            added: Some(route),
            ..Self::default()
        }
    }

    pub(super) fn withheld(&self) -> &[&'static str] {
        &self.withheld
    }

    /// Whether the process signs in with something other than its home's login.
    pub(super) fn keeps_credential(&self) -> bool {
        self.kept
            .iter()
            .any(|name| credential_overrides(Provider::Claude).contains(name))
    }

    /// The variable the process's work is charged to, or else the one that
    /// [leaves that open](crate::account::redirects). A plan's own token sent
    /// elsewhere leaves it open too.
    pub(super) fn charged(&self) -> Option<&'static str> {
        let kept = |name: &&str| self.kept.contains(name);
        let charged = DECIDING.into_iter().find(|name| kept(name));
        charged
            .filter(|name| *name != PLAN_TOKEN)
            .or_else(|| [ADDRESS, HEADERS].into_iter().find(|name| kept(name)))
            .or(charged)
    }

    /// The variable that says where the process's requests go. Claude prefers
    /// a cloud provider to an address.
    pub(super) fn route(&self) -> Option<&'static str> {
        DECIDING
            .into_iter()
            .chain([ADDRESS])
            .find(|name| is_route(name) && self.kept.contains(name))
    }

    /// Whether the process's work goes by one of these rather than by `own`,
    /// the account's [deciding setting](crate::account::claude_settings::deciding).
    /// An address only changes where a key of the account's own is sent.
    pub(super) fn outranks(&self, own: &str) -> bool {
        let Some(charged) = self.charged() else {
            return false;
        };
        let place = |name: &str| DECIDING.iter().position(|deciding| *deciding == name);
        match (place(own), place(charged)) {
            (Some(own), Some(charged)) => charged < own,
            (Some(_), None) => own == PLAN_TOKEN,
            (None, _) if own == ADDRESS => is_route(charged),
            (None, _) => charged != PLAN_TOKEN,
        }
    }

    /// What a reading says of this beside a setting of the account's own that
    /// its work goes by.
    pub(super) fn beside_own(&self) -> Option<ShellKey> {
        let recorded = self.recorded().filter(|recorded| !recorded.added)?;
        let route = recorded.route.filter(|route| route == ADDRESS);
        (route.is_some() || !recorded.withheld.is_empty()).then_some(ShellKey {
            route,
            sign_in: None,
            own_key: true,
            ..recorded
        })
    }

    /// What a reading of the account says of this, if anything.
    pub(super) fn recorded(&self) -> Option<ShellKey> {
        let charged = self.charged();
        let says = charged.is_some() || self.added.is_some() || !self.withheld.is_empty();
        says.then(|| ShellKey {
            withheld: self.withheld.iter().map(|&name| name.to_owned()).collect(),
            approval_unread: self.unread,
            route: self.added.or(self.route()).map(str::to_owned),
            added: self.added.is_some(),
            sign_in: charged
                .filter(|name| *name == PLAN_TOKEN)
                .map(str::to_owned),
            own_key: false,
        })
    }
}

/// The credentials and routes that an environment sets.
fn set_by(variable: &dyn Fn(&str) -> Option<String>) -> Vec<&'static str> {
    credential_overrides(Provider::Claude)
        .iter()
        .copied()
        .chain([ADDRESS, HEADERS])
        .filter(|name| {
            variable(name).is_some_and(|value| {
                if *name == HEADERS {
                    carry_a_credential(&value)
                } else {
                    takes_effect(name, &value)
                }
            })
        })
        .collect()
}

/// The home of a Claude process with this environment, and its global
/// configuration: inside a home the environment names, and otherwise beside
/// the default one.
fn files(variable: &dyn Fn(&str) -> Option<String>) -> Option<(PathBuf, PathBuf)> {
    let directory = |name: &str| {
        variable(name)
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
    };
    let explicit = home_variable(Provider::Claude).and_then(directory);
    explicit
        .map(|home| (home.clone(), home.join(".claude.json")))
        .or_else(|| directory("HOME").map(|user| (user.join(".claude"), user.join(".claude.json"))))
}

/// Decides for a Claude process with this environment. Reads the files of the
/// home it would use, and only where the environment sets one of these at all.
pub fn decide(variable: &dyn Fn(&str) -> Option<String>) -> Decision {
    let mut set = set_by(variable);
    if set.is_empty() {
        return Decision::default();
    }
    let keep = |kept| Decision {
        kept,
        ..Decision::default()
    };
    let Some((home, config)) = files(variable) else {
        return keep(set);
    };
    let own = own(&home);
    if own.placed {
        set.retain(|name| *name != ADDRESS);
    }
    // An account set up with a gateway but no key for it may take one from
    // here. Work doesn't go there by itself.
    if set.iter().any(|name| is_route(name)) || own.route && own.credential.is_none() {
        return keep(set);
    }
    let approved = if own.credential.is_some() {
        Some(false)
    } else {
        let SignIn {
            stored,
            key_answers,
        } = sign_in(&home, &config);
        // The environment's own plan token is a sign-in too.
        if !stored && !set.contains(&PLAN_TOKEN) {
            return keep(set);
        }
        if set.contains(&API_KEY) {
            key_answers
                .zip(variable(API_KEY))
                .and_then(|(answers, key)| approved(&answers, &key))
        } else {
            Some(false)
        }
    };
    let (kept, withheld) = set.into_iter().partition(|name| {
        name.starts_with(PLAN_PREFIX) || approved == Some(true) && [API_KEY, HEADERS].contains(name)
    });
    Decision {
        withheld,
        kept,
        unread: approved.is_none(),
        added: None,
    }
}

/// Whether a Claude process with this environment has a sign-in, a key or a
/// cloud provider of the reader's, so that it needs none of its project's.
/// Settings that can't be read may hold one.
pub fn has_own(variable: &dyn Fn(&str) -> Option<String>) -> bool {
    set_by(variable).iter().any(|name| *name != ADDRESS)
        || files(variable).is_some_and(|(home, config)| {
            !matches!(deciding(&home), Ok(None | Some(ADDRESS))) || sign_in(&home, &config).stored
        })
}

/// Takes from the environment of a Claude process about to start what it is
/// to go without, and returns those names.
pub fn withhold(environment: &mut BTreeMap<String, String>) -> Vec<&'static str> {
    let Decision { withheld, .. } = decide(&|name| environment.get(name).cloned());
    for name in &withheld {
        environment.remove(*name);
    }
    withheld
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;
    use crate::account::probe::reset_transport::BASE;

    const KEY: &str = "fake-key-0123456789-abcdefghijklmnop";

    fn environment(user: &Path, set: &[(&str, &str)]) -> BTreeMap<String, String> {
        set.iter()
            .copied()
            .chain([("HOME", user.to_str().unwrap()), ("EDITOR", "vi")])
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    fn decided(user: &Path, set: &[(&str, &str)]) -> Decision {
        let environment = environment(user, set);
        decide(&|name| environment.get(name).cloned())
    }

    /// A user folder whose default Claude home is signed in, with this global
    /// configuration.
    fn user(config: Option<&str>) -> tempfile::TempDir {
        let user = tempfile::tempdir().unwrap();
        let home = user.path().join(".claude");
        fs::create_dir(&home).unwrap();
        store_fake_sign_in(&home);
        if let Some(config) = config {
            fs::write(user.path().join(".claude.json"), config).unwrap();
        }
        user
    }

    const ROUTES: [(&str, &str); 7] = [
        (ADDRESS, "https://fake.invalid"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_VERTEX", "true"),
        ("CLAUDE_CODE_USE_FOUNDRY", "1"),
        ("CLAUDE_CODE_USE_MANTLE", "1"),
        ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "1"),
        ("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "1"),
    ];

    #[test]
    fn a_route_is_kept_beside_a_sign_in_with_all_that_belongs_to_it() {
        let user = user(None);
        for route in ROUTES {
            for with in [None, Some(API_KEY), Some("ANTHROPIC_AUTH_TOKEN")] {
                let mut set = vec![
                    route,
                    (HEADERS, "Authorization: fake"),
                    ("AWS_REGION", "fake-region"),
                    ("ANTHROPIC_MODEL", "fake-model"),
                ];
                set.extend(with.map(|name| (name, KEY)));
                let mut environment = environment(user.path(), &set);
                let before = environment.clone();
                assert!(withhold(&mut environment).is_empty(), "{set:?}");
                assert_eq!(environment, before);

                let decision = decided(user.path(), &set);
                assert_eq!(decision.route(), Some(route.0));
                let charged = if route.0 == ADDRESS {
                    with.unwrap_or(ADDRESS)
                } else {
                    route.0
                };
                assert_eq!(decision.charged(), Some(charged));
                let recorded = decision.recorded().unwrap();
                assert_eq!(recorded.route.as_deref(), Some(route.0));
                assert!(recorded.withheld.is_empty() && !recorded.added);
            }
        }
    }

    /// A switch that is off leads nowhere, so a key beside it is a lone one.
    #[test]
    fn a_route_turned_off_is_none() {
        let user = user(None);
        for off in ["0", "false", ""] {
            for (route, _) in ROUTES {
                let off = if route == ADDRESS { "" } else { off };
                assert_eq!(decided(user.path(), &[(route, off)]), Decision::default());
                let decision = decided(user.path(), &[(route, off), (API_KEY, KEY)]);
                assert_eq!(decision.withheld, [API_KEY], "{route}");
            }
        }
    }

    #[test]
    fn an_added_account_names_the_route_it_goes_without() {
        for (route, _) in ROUTES {
            let decision = Decision::of_added(route);
            let recorded = decision.recorded().unwrap();
            assert!(recorded.added && recorded.withheld.is_empty());
            assert_eq!(recorded.route.as_deref(), Some(route));
            assert_eq!(decision.charged(), None);
        }
    }

    #[test]
    fn a_stored_sign_in_goes_without_a_lone_credential() {
        let user = user(None);
        for name in credential_overrides(Provider::Claude)
            .iter()
            .copied()
            .chain([HEADERS])
            .filter(|name| !is_route(name) && !name.starts_with(PLAN_PREFIX))
        {
            let value = if name == HEADERS {
                "x-api-key: fake"
            } else {
                KEY
            };
            let mut environment = environment(user.path(), &[(name, value)]);
            assert_eq!(withhold(&mut environment), [name]);
            assert_eq!(
                environment.keys().collect::<Vec<_>>(),
                ["EDITOR", "HOME"],
                "{name}"
            );
        }
        // Neither of these is a credential.
        for set in [(API_KEY, " "), (HEADERS, "X-Trace: fake")] {
            assert_eq!(decided(user.path(), &[set]), Decision::default());
        }
    }

    #[test]
    fn a_key_is_kept_only_where_it_is_the_only_sign_in() {
        let set = [(API_KEY, KEY)];
        let signed_out = tempfile::tempdir().unwrap();
        let decision = decided(signed_out.path(), &set);
        assert!(decision.withheld.is_empty());
        assert_eq!(decision.charged(), Some(API_KEY));
        assert_eq!(decision.recorded(), Some(ShellKey::default()));

        let decision = decided(user(None).path(), &set);
        assert_eq!(decision.withheld, [API_KEY]);
        assert!(!decision.unread && !decision.keeps_credential());

        // A plan's token beside it is a sign-in as well.
        let set = [(API_KEY, KEY), (PLAN_TOKEN, "fake")];
        let decision = decided(signed_out.path(), &set);
        assert_eq!(decision.withheld, [API_KEY]);
        assert_eq!(decision.kept, [PLAN_TOKEN]);
        let recorded = decision.recorded().unwrap();
        assert_eq!(recorded.sign_in.as_deref(), Some(PLAN_TOKEN));
    }

    #[test]
    fn a_key_claude_has_on_record_as_approved_is_kept() {
        let tail = &KEY[KEY.len() - APPROVED_TAIL..];
        let set = [(API_KEY, KEY), (PLAN_TOKEN, "fake")];
        let answered = |approved: &str, rejected: &str| {
            let record = format!(
                r#"{{"customApiKeyResponses":{{"approved":{approved},"rejected":{rejected}}}}}"#
            );
            decided(user(Some(&record)).path(), &set)
        };
        let approved = answered(&format!(r#"["other","{tail}"]"#), "[]");
        // Claude prefers the key to the plan's own token.
        assert_eq!(approved.kept, [API_KEY, PLAN_TOKEN]);
        assert!(approved.withheld.is_empty());
        assert_eq!(approved.charged(), Some(API_KEY));

        // Claude itself would use it in a chat all the same.
        let rejected = answered("[]", &format!(r#"["{tail}"]"#));
        assert!(!rejected.unread);
        assert_eq!(rejected.kept, [PLAN_TOKEN]);
        assert_eq!(rejected.withheld, [API_KEY]);
    }

    #[test]
    fn an_approval_that_cannot_be_read_leaves_the_plan_and_says_so() {
        for record in [
            "not json",
            r#"{"customApiKeyResponses":[]}"#,
            r#"{"customApiKeyResponses":{"approved":"all"}}"#,
        ] {
            let user = user(Some(record));
            let decision = decided(user.path(), &[(API_KEY, KEY)]);
            assert_eq!(decision.withheld, [API_KEY], "{record}");
            assert!(decision.recorded().unwrap().approval_unread, "{record}");
            // There is nothing to approve about the others.
            let decision = decided(user.path(), &[("ANTHROPIC_AUTH_TOKEN", "fake")]);
            assert!(!decision.unread, "{record}");
        }
    }

    /// It bills nothing per use, and may be all that a machine without a
    /// window signs in with. The row says that it is used.
    #[test]
    fn a_plans_own_token_stays_beside_a_stored_sign_in() {
        let user = user(None);
        let decision = decided(user.path(), &[(PLAN_TOKEN, "fake")]);
        assert!(decision.withheld.is_empty() && decision.keeps_credential());
        let recorded = decision.recorded().unwrap();
        assert_eq!(recorded.sign_in.as_deref(), Some(PLAN_TOKEN));

        let decision = decided(user.path(), &[(PLAN_TOKEN, "fake"), (API_KEY, KEY)]);
        let recorded = decision.recorded().unwrap();
        assert_eq!(recorded.withheld, [API_KEY]);
        assert_eq!(recorded.sign_in.as_deref(), Some(PLAN_TOKEN));
    }

    /// A key from the environment stays beside settings of the account's own
    /// only where those name a gateway without a key for it.
    #[test]
    fn a_home_with_settings_of_its_own_takes_only_a_key_that_they_lack() {
        const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
        const BEDROCK: &str = "CLAUDE_CODE_USE_BEDROCK";
        let user = user(None);
        let settings = user.path().join(".claude/settings.json");
        let elsewhere = "https://fake.invalid";
        let claude = format!("{}/", BASE.to_uppercase());
        for (own, kept) in [
            (&[(ADDRESS, elsewhere)][..], true),
            (&[(BEDROCK, "1")], true),
            (&[(API_KEY, KEY)], false),
            (&[(PLAN_TOKEN, "fake")], false),
            (&[(ADDRESS, elsewhere), (API_KEY, KEY)], false),
            (&[(ADDRESS, elsewhere), (HEADERS, "x-api-key: fake")], false),
            // Claude's own address is no gateway.
            (&[(ADDRESS, claude.as_str())], false),
        ] {
            let own: BTreeMap<_, _> = own.iter().copied().collect();
            fs::write(&settings, serde_json::json!({ "env": own }).to_string()).unwrap();
            let decision = decided(user.path(), &[(TOKEN, "fake")]);
            assert_eq!(decision.kept == [TOKEN], kept, "{own:?}");
            assert_eq!(decision.withheld == [TOKEN], !kept, "{own:?}");

            // Where the account says itself where to go, it goes there.
            let shell = [(TOKEN, "fake"), (ADDRESS, "https://other.invalid")];
            let decision = decided(user.path(), &shell);
            let followed = ![ADDRESS, BEDROCK].iter().any(|name| own.contains_key(name));
            assert_eq!(decision.route(), followed.then_some(ADDRESS), "{own:?}");
            assert_eq!(decision.kept.contains(&TOKEN), kept || followed, "{own:?}");
        }
    }

    #[test]
    fn a_row_goes_by_the_setting_that_claude_does() {
        const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
        let kept = |kept: &[&'static str]| Decision {
            kept: kept.to_vec(),
            ..Decision::default()
        };
        for (shell, own, outranks) in [
            (&[ADDRESS, TOKEN][..], API_KEY, true),
            (&[ADDRESS, API_KEY], TOKEN, false),
            (&[ADDRESS], API_KEY, false),
            (&[ADDRESS], PLAN_TOKEN, true),
            (&["CLAUDE_CODE_USE_BEDROCK"], ADDRESS, true),
            (&[TOKEN], ADDRESS, false),
            (&[PLAN_TOKEN], API_KEY, false),
        ] {
            assert_eq!(kept(shell).outranks(own), outranks, "{shell:?} {own}");
        }
        // The key is the account's, and the address it goes to isn't.
        let beside = kept(&[ADDRESS]).beside_own().unwrap();
        assert!(beside.own_key);
        assert_eq!(beside.route.as_deref(), Some(ADDRESS));
        assert_eq!(kept(&[TOKEN]).beside_own(), None);
    }

    #[test]
    fn a_process_has_its_own_payer_by_a_login_a_key_or_a_provider() {
        let has_own = |user: &Path, set: &[(&str, &str)]| {
            let environment = environment(user, set);
            has_own(&|name| environment.get(name).cloned())
        };
        assert!(has_own(user(None).path(), &[]));
        let signed_out = tempfile::tempdir().unwrap();
        assert!(!has_own(signed_out.path(), &[]));
        // An address alone pays for nothing.
        assert!(!has_own(signed_out.path(), &[ROUTES[0]]));
        assert!(has_own(signed_out.path(), &[ROUTES[1]]));
        assert!(has_own(signed_out.path(), &[(API_KEY, KEY)]));
        let home = signed_out.path().join(".claude");
        fs::create_dir(&home).unwrap();
        for (settings, own) in [
            ("{}", false),
            (
                r#"{"env":{"ANTHROPIC_BASE_URL":"https://fake.invalid"}}"#,
                false,
            ),
            (r#"{"apiKeyHelper":"/fake/helper"}"#, true),
            ("{", true),
        ] {
            fs::write(home.join("settings.json"), settings).unwrap();
            assert_eq!(has_own(signed_out.path(), &[]), own, "{settings}");
        }
    }
}
