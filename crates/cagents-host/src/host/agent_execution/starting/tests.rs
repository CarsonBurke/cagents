use super::*;
use crate::agent_execution::{Surface, Target};

fn spec(provider: Provider, directory: &std::path::Path) -> Spec {
    Spec {
        provider,
        account: None,
        target: Target {
            repository: directory.to_owned(),
            directory: directory.to_owned(),
            placement: None,
        },
        surface: Surface::Chat,
        model: None,
        permission_mode: None,
        reasoning_effort: None,
    }
}

fn chosen(provider: Provider, model: Option<&str>, mode: Option<&str>) -> Defaults {
    let mut settings = AppSettings::default();
    if let Some(model) = model {
        settings.set_chat_model_preference(provider, Some(model.into()), Some("high".into()));
    }
    if let Some(mode) = mode {
        settings.set_chat_permission_mode(provider, mode);
    }
    Defaults::of(&settings)
}

/// What [`Starting::of`] leaves open in a spec that names nothing.
fn everything(defaults: Defaults) -> Starting {
    Starting {
        defaults,
        model: true,
        effort: true,
        mode: true,
    }
}

fn catalog(ids: &[&str]) -> CatalogObservation {
    serde_json::from_value(serde_json::json!({
        "models": ids.iter().map(|id| serde_json::json!({
            "id": id, "label": id.to_uppercase(), "reasoning": ["low", "high"],
        })).collect::<Vec<_>>(),
        "observed_at": 1,
        "default_model": ids.first(),
    }))
    .unwrap()
}

/// A Claude account whose own settings hold `policy`.
fn claude(home: &std::path::Path, policy: &str) -> Account {
    std::fs::write(home.join("settings.json"), policy).unwrap();
    Account::managed(Provider::Claude, uuid::Uuid::from_u128(1), home.to_owned())
}

#[test]
fn a_new_agent_starts_on_the_chosen_model_effort_and_mode() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let starting = everything(chosen(Provider::Claude, Some("opus"), Some("acceptEdits")));
    let mut spec = spec(Provider::Claude, home.path());
    // The choice of an account goes by the model.
    starting.name_model(&mut spec);
    assert_eq!(spec.model.as_deref(), Some("opus"));
    let replaced = starting
        .settle(&mut spec, &account, Some(&catalog(&["sonnet", "opus"])))
        .unwrap();
    assert!(replaced.is_empty(), "{replaced:?}");
    assert_eq!(spec.model.as_deref(), Some("opus"));
    assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(spec.permission_mode.as_deref(), Some("acceptEdits"));
}

/// An effort the model doesn't take is dropped alone, and said.
#[test]
fn an_effort_the_model_does_not_take_gives_way_and_is_said() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let starting = Starting {
        mode: false,
        ..everything(chosen(Provider::Claude, Some("opus"), None))
    };
    let mut catalog = catalog(&["sonnet", "opus"]);
    catalog.catalog.models[1].reasoning = vec!["low".into()];
    let mut spec = spec(Provider::Claude, home.path());
    starting.name_model(&mut spec);
    let replaced = starting
        .settle(&mut spec, &account, Some(&catalog))
        .unwrap();
    assert_eq!(spec.model.as_deref(), Some("opus"));
    assert_eq!(spec.reasoning_effort, None);
    let said: Vec<_> = replaced.iter().map(Replaced::sentence).collect();
    assert_eq!(
        said,
        ["Claude Code doesn't list high effort for opus, so this chat uses its default effort."]
    );
}

/// An effort the request names is checked against the model it goes to, also
/// where that is the person's default.
#[test]
fn a_named_effort_is_checked_with_a_default_model() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let starting = Starting {
        effort: false,
        mode: false,
        ..everything(chosen(Provider::Claude, Some("opus"), None))
    };
    let catalog = catalog(&["sonnet", "opus"]);
    let mut spec = Spec {
        reasoning_effort: Some("max".into()),
        ..spec(Provider::Claude, home.path())
    };
    starting.name_model(&mut spec);
    let replaced = starting
        .settle(&mut spec, &account, Some(&catalog))
        .unwrap();
    assert!(replaced.is_empty(), "{replaced:?}");
    assert_eq!(spec.reasoning_effort.as_deref(), Some("max"));
    assert_eq!(
        unlisted(&spec, Some(&catalog)).as_deref(),
        Some(
            "Claude Code doesn't list max effort for opus, so the agent may run at another. It lists: low, high."
        )
    );
}

/// With no list of the account's own to go by, what the person chose is
/// passed on rather than swapped.
#[test]
fn a_default_no_list_speaks_against_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let starting = everything(chosen(Provider::Claude, Some("opus-old"), None));
    let mut spec = spec(Provider::Claude, home.path());
    starting.name_model(&mut spec);
    let replaced = starting.settle(&mut spec, &account, None).unwrap();
    assert!(replaced.is_empty(), "{replaced:?}");
    assert_eq!(spec.model.as_deref(), Some("opus-old"));
    assert_eq!(spec.reasoning_effort.as_deref(), Some("high"));
}

#[test]
fn what_the_account_does_not_offer_gives_way_and_is_said() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(
        home.path(),
        r#"{"disableAutoMode":"disable","permissions":{"disableBypassPermissionsMode":"disable"}}"#,
    );
    let starting = everything(chosen(
        Provider::Claude,
        Some("opus-old"),
        Some("bypassPermissions"),
    ));
    let mut spec = spec(Provider::Claude, home.path());
    starting.name_model(&mut spec);
    let replaced = starting
        .settle(&mut spec, &account, Some(&catalog(&["sonnet", "opus"])))
        .unwrap();
    assert_eq!(spec.model, None);
    assert_eq!(spec.reasoning_effort, None);
    assert_eq!(spec.permission_mode.as_deref(), Some("acceptEdits"));
    assert_eq!(
        replaced,
        [
            Replaced::Model {
                provider: Provider::Claude,
                chosen: "opus-old".into(),
                used: Some("SONNET".into()),
            },
            Replaced::Permission {
                provider: Provider::Claude,
                chosen: "bypassPermissions".into(),
                used: Some("acceptEdits".into()),
            },
        ]
    );
}

#[test]
fn a_mode_this_build_cant_place_starts_nothing() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let starting = everything(chosen(Provider::Claude, None, Some("future")));
    let mut spec = spec(Provider::Claude, home.path());
    let refusal = starting.settle(&mut spec, &account, None).unwrap_err();
    assert!(
        refusal.contains("Choose its permissions to start"),
        "{refusal}"
    );
    assert_eq!(spec.permission_mode, None);
}

#[test]
fn a_named_model_keeps_its_own_effort_and_a_missing_one_can_mean_the_providers() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let defaults = chosen(Provider::Claude, Some("opus"), Some("manual"));
    // What a phone's start leaves out of its model is a choice of its own.
    let mut spec = spec(Provider::Claude, home.path());
    let starting = Starting {
        defaults,
        model: false,
        effort: false,
        mode: true,
    };
    starting.name_model(&mut spec);
    starting.settle(&mut spec, &account, None).unwrap();
    assert_eq!(spec.model, None);
    assert_eq!(spec.reasoning_effort, None);
    assert_eq!(spec.permission_mode.as_deref(), Some("manual"));
}

/// A model or effort a request names that the account's list lacks is passed
/// on and said, except a Claude name that needs no listing.
#[test]
fn a_named_model_or_effort_the_account_does_not_list_is_said() {
    let directory = std::path::Path::new("/project");
    let said = |provider, model: &str, effort: Option<&str>, listed: &[&str]| {
        let named = Spec {
            model: Some(model.into()),
            reasoning_effort: effort.map(str::to_owned),
            ..spec(provider, directory)
        };
        unlisted(&named, Some(&catalog(listed)))
    };
    let codex = ["gpt-a", "gpt-b"];
    assert_eq!(
        said(Provider::Codex, "gpt-c", Some("high"), &codex).as_deref(),
        Some(
            "Codex doesn't list gpt-c for this account, so the agent may stop or run on another model. It lists: gpt-a, gpt-b."
        )
    );
    assert_eq!(said(Provider::Codex, "gpt-b", Some("high"), &codex), None);
    assert_eq!(
        said(Provider::Codex, "gpt-b", Some("max"), &codex).as_deref(),
        Some(
            "Codex doesn't list max effort for gpt-b, so the agent may run at another. It lists: low, high."
        )
    );
    let claude = ["default", "opus"];
    for model in ["default", "opus", "opus[1m]", "opusplan", "claude-old-1"] {
        assert_eq!(
            said(Provider::Claude, model, None, &claude),
            None,
            "{model}"
        );
    }
    assert!(said(Provider::Claude, "opuss", None, &claude).is_some());
    // Its default's label alone can name the model that `sonnet` means.
    let mut only_default = catalog(&["default"]);
    only_default.catalog.models[0].label = "Default (Sonnet)".into();
    for model in ["sonnet", "sonnet[1m]", "haiku", "fable", "best", "best[1m]"] {
        let named = Spec {
            model: Some(model.into()),
            ..spec(Provider::Claude, directory)
        };
        assert_eq!(unlisted(&named, Some(&only_default)), None, "{model}");
    }
    // An ACP chat refuses one itself, and no list says nothing.
    assert_eq!(said(Provider::Muse, "gone", None, &["spark"]), None);
    let named = Spec {
        model: Some("gpt-c".into()),
        ..spec(Provider::Codex, directory)
    };
    assert_eq!(unlisted(&named, None), None);
}

/// An agent that starts on another account than it was accepted with keeps the
/// model its request named, while one that was only a default is settled again.
#[test]
fn only_a_default_model_gives_way_to_what_another_account_lists() {
    let home = tempfile::tempdir().unwrap();
    let account = claude(home.path(), "{}");
    let asked = spec(Provider::Claude, home.path());
    let accepted = Spec {
        model: Some("spark".into()),
        reasoning_effort: Some("high".into()),
        permission_mode: Some("default".into()),
        ..asked.clone()
    };
    let settled = |models: Option<&[&str]>| {
        let mut spec = accepted.clone();
        Starting::accepted(&accepted, &asked)
            .unwrap()
            .settle(&mut spec, &account, models.map(catalog).as_ref())
            .unwrap();
        spec
    };
    assert_eq!(settled(None), accepted);
    assert_eq!(settled(Some(&["spark"])), accepted);
    assert_eq!(
        settled(Some(&["sonnet"])),
        Spec {
            model: None,
            reasoning_effort: None,
            ..accepted.clone()
        }
    );

    assert!(Starting::accepted(&accepted, &accepted).is_none());
    assert_eq!(
        not_offered(&accepted, Some(&catalog(&["sonnet"]))),
        Some("spark")
    );
    assert_eq!(not_offered(&accepted, Some(&catalog(&["spark"]))), None);
    assert_eq!(not_offered(&accepted, None), None);
}
