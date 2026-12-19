use super::{ActiveModel, Model};
use serde_json::json;

#[test]
fn legacy_active_model_json_defaults_to_no_reported_aliases() {
    let model: ActiveModel = serde_json::from_value(json!({
        "id":"claude-sonnet-5-5","label":"Sonnet 5.5",
        "reasoning":"high","default_reasoning":null
    }))
    .unwrap();
    assert!(model.aliases.is_empty());
}

#[test]
fn unresolved_custom_model_does_not_take_a_malformed_alias_label() {
    let entries = json!([{"resolvedModel":"custom-model","displayName":"Unidentified alias"}]);
    assert_eq!(
        Model::claude_model_label(entries.as_array().unwrap(), "custom-model"),
        "custom-model"
    );
}

#[test]
fn default_alias_uses_a_resolved_peer_label_or_the_reported_id() {
    for (entries, expected) in [
        (
            json!([
                {"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)"},
                {"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5"}
            ]),
            "Default (Opus 5.5)",
        ),
        (
            json!([
                {"value":"default","resolvedModel":"claude-sonnet-5-5","displayName":"Default (recommended)"},
                {"value":"opusplan","resolvedModel":"claude-sonnet-5-5","displayName":"Opus Plan"},
                {"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet 5.5"}
            ]),
            "Default (Sonnet 5.5)",
        ),
        (
            json!([
                {"value":"default","resolvedModel":"claude-unknown-6","displayName":"Default (recommended)"}
            ]),
            "Default (claude-unknown-6)",
        ),
        (
            json!([
                {"value":"default","displayName":"Default (recommended)"}
            ]),
            "Default (recommended)",
        ),
    ] {
        let entries = entries.as_array().unwrap();
        let mut models = entries
            .iter()
            .filter_map(Model::from_claude)
            .collect::<Vec<_>>();
        Model::resolve_claude_labels(&mut models, entries);
        assert_eq!(models[0].id, "default");
        assert_eq!(models[0].label, expected);
    }
}
