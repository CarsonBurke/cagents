use super::*;
use crate::{
    agent::Provider,
    agent_execution::{Surface, Target},
};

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
