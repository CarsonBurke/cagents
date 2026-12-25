//! Where the environment cagents was started with has Claude's requests go: to
//! another address, or to a cloud provider.
//!
//! An account the reader added has a sign-in of its own, which nobody meant
//! for that address. Its processes go without the route and all that belongs
//! to it. The provider's own login follows it, with the key or token beside
//! it: see [`probe::shell_key`](super::probe::shell_key).
//!
//! Only the *names* of variables leave this module, never a value.

use std::{collections::BTreeSet, path::Path};

use super::{
    claude_settings::{
        ADDRESS, CREDENTIALS, DECIDING, HEADERS, model_variables, own, takes_effect,
    },
    credential_overrides, home_variable,
};
use crate::{agent::Provider, model::LaunchRecipe};

/// Whether the variable `name` says where requests go.
pub(crate) fn is_route(name: &str) -> bool {
    name == ADDRESS || name.starts_with("CLAUDE_CODE_USE_")
}

/// The variable of an environment that says where Claude's requests go. Claude
/// prefers a cloud provider to an address.
pub fn route(variable: &dyn Fn(&str) -> Option<String>) -> Option<&'static str> {
    DECIDING.into_iter().chain([ADDRESS]).find(|name| {
        is_route(name) && variable(name).is_some_and(|value| takes_effect(name, &value))
    })
}

pub(super) fn inherited(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// What an environment sets besides credentials that is meant for where it
/// has requests go: the address itself, what is sent along, and the models
/// that it has names of its own for.
fn companions(variable: &dyn Fn(&str) -> Option<String>) -> impl Iterator<Item = &'static str> {
    let is_set = move |name: &&str| variable(name).is_some_and(|value| takes_effect(name, &value));
    let models = route(variable).into_iter().flat_map(|_| model_variables());
    [ADDRESS, HEADERS].into_iter().chain(models).filter(is_set)
}

/// Every variable that an added account goes without in this environment.
pub(super) fn belonging(
    variable: &dyn Fn(&str) -> Option<String>,
) -> impl Iterator<Item = &'static str> {
    credential_overrides(Provider::Claude)
        .iter()
        .copied()
        .chain(companions(variable))
}

/// Whether `names`, which a process goes without, are those of a Claude
/// account the reader added.
pub fn is_added(names: &BTreeSet<String>) -> bool {
    [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
    ]
    .iter()
    .all(|name| names.contains(*name))
}

/// Whether an added account with this `home` goes where the environment says:
/// that sets an address, and the account's own settings a key or token without
/// saying where it is for. A plan's own token is for Claude.
pub(super) fn follows(variable: &dyn Fn(&str) -> Option<String>, home: &Path) -> bool {
    variable(ADDRESS).is_some_and(|address| takes_effect(ADDRESS, &address)) && {
        let own = own(home);
        !own.placed
            && own
                .credential
                .is_some_and(|name| CREDENTIALS.contains(&name))
    }
}

/// Adds to `names`, which the process of `recipe` goes without, what belongs
/// to a route it would follow. Reads the account's settings only where there
/// is something to add.
pub(super) fn withhold(recipe: &LaunchRecipe, names: &mut BTreeSet<String>) {
    if !is_added(names) {
        return;
    }
    let variable = |name: &str| {
        let own = recipe.environment.get(name).cloned();
        own.or_else(|| inherited(name))
    };
    let left: Vec<_> = companions(&variable).map(str::to_owned).collect();
    let home = home_variable(Provider::Claude).and_then(variable);
    if left.is_empty() || home.is_some_and(|home| follows(&variable, Path::new(&home))) {
        return;
    }
    names.extend(left);
}

/// Whether an added account goes without `name` only as it belongs to a route,
/// and not as a credential that would take its sign-in's place.
#[cfg(feature = "host")]
pub(crate) fn is_companion(name: &str) -> bool {
    [ADDRESS, HEADERS].contains(&name) || model_variables().any(|model| model == name)
}

/// Takes from both environments of one process of `recipe` what belongs to a
/// route that either follows: one started before added accounts went without
/// it goes on without it, which is no difference between accounts.
#[cfg(feature = "host")]
pub fn set_aside(
    recipe: &LaunchRecipe,
    environments: [&mut std::collections::BTreeMap<String, String>; 2],
) {
    if !is_added(&super::login_overrides(recipe)) {
        return;
    }
    let names: BTreeSet<_> = environments
        .iter()
        .flat_map(|environment| {
            belonging(&|name| environment.get(name).cloned()).collect::<Vec<_>>()
        })
        .collect();
    for environment in environments {
        environment.retain(|name, _| !names.contains(name.as_str()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::account::Account;

    const ROUTES: [(&str, &str); 7] = [
        (ADDRESS, "https://fake.invalid"),
        ("CLAUDE_CODE_USE_BEDROCK", "1"),
        ("CLAUDE_CODE_USE_VERTEX", "true"),
        ("CLAUDE_CODE_USE_FOUNDRY", "1"),
        ("CLAUDE_CODE_USE_MANTLE", "1"),
        ("CLAUDE_CODE_USE_ANTHROPIC_AWS", "1"),
        ("CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD", "1"),
    ];
    const HOME: &str = "/cagents-fixture/added";

    fn environment(set: &[(&str, &str)]) -> BTreeMap<String, String> {
        set.iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// The recipe of a chat on an added account.
    fn recipe() -> LaunchRecipe {
        let mut recipe = LaunchRecipe {
            program: "claude".into(),
            arguments: Vec::new(),
            working_directory: "/fixture".into(),
            environment: BTreeMap::new(),
            unset_environment: BTreeSet::new(),
        };
        Account::linked(Provider::Claude, uuid::Uuid::from_u128(7), HOME.into())
            .bind_launch(&mut recipe)
            .unwrap();
        recipe
    }

    #[test]
    fn an_added_account_goes_without_a_route() {
        for (name, value) in ROUTES {
            // Binding the account takes the credentials along with it, as
            // another environment brings them back.
            let mut recipe = recipe();
            recipe.environment.extend(environment(&[
                (name, value),
                (HEADERS, "X-Fake: made-up"),
                ("ANTHROPIC_AUTH_TOKEN", "fake-token"),
                ("ANTHROPIC_MODEL", "fake-model"),
                ("ANTHROPIC_SMALL_FAST_MODEL", "haiku"),
                ("EDITOR", "vi"),
            ]));
            let names = super::super::launch_credential_overrides(&recipe);
            let left: Vec<_> = recipe
                .environment
                .keys()
                .filter(|name| !names.contains(*name))
                .map(String::as_str)
                .collect();
            assert_eq!(
                left,
                ["ANTHROPIC_SMALL_FAST_MODEL", "CLAUDE_CONFIG_DIR", "EDITOR"],
                "{name}"
            );
        }
    }

    /// Headers can carry a credential by themselves.
    #[test]
    fn an_added_account_goes_without_headers_but_keeps_a_model() {
        let mut recipe = recipe();
        recipe.environment.extend(environment(&[
            (HEADERS, "x-api-key: fake-key"),
            ("ANTHROPIC_MODEL", "fake-model"),
        ]));
        let names = super::super::launch_credential_overrides(&recipe);
        assert!(names.contains(HEADERS) && !names.contains("ANTHROPIC_MODEL"));
    }

    /// The key set up for the account is for the address that is set beside
    /// it in the environment, unless the account names one itself. A plan's
    /// token is for none, and headers go only where the address does.
    #[test]
    fn a_key_of_an_added_account_goes_where_the_environment_says() {
        const KEY: &str = r#""ANTHROPIC_AUTH_TOKEN":"fake-token""#;
        const PLAN: &str = r#""CLAUDE_CODE_OAUTH_TOKEN":"fake-token""#;
        const ELSEWHERE: &str = r#""ANTHROPIC_BASE_URL":"https://other.invalid""#;
        let claude = format!(r#""{ADDRESS}":"{}/""#, super::super::probe::CLAUDE_ADDRESS);
        let home = tempfile::tempdir().unwrap();
        let mut recipe = recipe();
        recipe.environment.extend(environment(&[
            ("CLAUDE_CONFIG_DIR", home.path().to_str().unwrap()),
            (ADDRESS, "https://fake.invalid"),
            (HEADERS, "Authorization: fake"),
            ("ANTHROPIC_API_KEY", "fake-key"),
        ]));
        for (own, kept) in [
            (String::new(), false),
            (KEY.to_owned(), true),
            (PLAN.to_owned(), false),
            (ELSEWHERE.to_owned(), false),
            (format!("{KEY},{ELSEWHERE}"), false),
            (format!("{KEY},{claude}"), false),
        ] {
            let settings = format!(r#"{{"env":{{{own}}}}}"#);
            std::fs::write(home.path().join("settings.json"), settings).unwrap();
            let names = super::super::launch_credential_overrides(&recipe);
            assert_eq!(!names.contains(ADDRESS), kept, "{own}");
            assert_eq!(!names.contains(HEADERS), kept, "{own}");
            assert!(names.contains("ANTHROPIC_API_KEY"), "{own}");
        }
        // Without an address the headers have nowhere to go.
        let settings = format!(r#"{{"env":{{{KEY}}}}}"#);
        std::fs::write(home.path().join("settings.json"), settings).unwrap();
        recipe.environment.remove(ADDRESS);
        assert!(super::super::launch_credential_overrides(&recipe).contains(HEADERS));
    }

    #[test]
    fn a_route_turned_off_is_none() {
        for (name, _) in ROUTES {
            let off = if name == ADDRESS { "" } else { "0" };
            let set = environment(&[(name, off), ("ANTHROPIC_API_KEY", "fake-key")]);
            assert_eq!(route(&|name| set.get(name).cloned()), None, "{name}");
        }
    }

    /// A process from before added accounts went without a route differs by
    /// that alone, and any other setting still tells two apart.
    #[cfg(feature = "host")]
    #[test]
    fn only_what_belongs_to_a_route_is_set_aside() {
        let recipe = recipe();
        let mut followed = environment(&[
            (ADDRESS, "https://fake.invalid"),
            ("ANTHROPIC_AUTH_TOKEN", "fake-token"),
            ("CLAUDE_CONFIG_DIR", HOME),
            ("ANTHROPIC_LOG", "debug"),
        ]);
        let mut own = environment(&[("CLAUDE_CONFIG_DIR", HOME), ("ANTHROPIC_LOG", "debug")]);
        let expected = own.clone();
        set_aside(&recipe, [&mut followed, &mut own]);
        assert_eq!((&followed, &own), (&expected, &expected));

        // Without a route they are compared as they are.
        followed.insert("ANTHROPIC_MODEL".into(), "fake-model".into());
        set_aside(&recipe, [&mut followed, &mut own]);
        assert_ne!(followed, own);
        // As are those of the provider's own login.
        let system = LaunchRecipe {
            unset_environment: BTreeSet::new(),
            ..recipe
        };
        followed.insert(ADDRESS.into(), "https://fake.invalid".into());
        set_aside(&system, [&mut followed, &mut own]);
        assert!(followed.contains_key(ADDRESS));
    }
}
