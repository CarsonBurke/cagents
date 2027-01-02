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
fn a_model_listed_by_alias_and_by_date_is_offered_once() {
    let listed = [
        ("anthropic/claude-opus-4-5", "Claude Opus 4.5"),
        ("anthropic/claude-opus-4-5-20251101", "Claude Opus 4.5"),
        ("anthropic/claude-opus-4-1", "Claude Opus 4.1"),
        ("anthropic/claude-opus-4-1-20250805", "Claude 4.1 Opus"),
        ("anthropic/claude-sonnet-4-0", "Claude Sonnet 4"),
        ("anthropic/claude-sonnet-4-20250514", "Claude Sonnet 4"),
        // Another provider's, another name, and one with no alias.
        ("bedrock/claude-opus-4-5-20251101", "Claude Opus 4.5"),
        ("openai/gpt-4o", "GPT-4o"),
        ("openai/gpt-4o-20240806", "GPT-4o (August)"),
        ("anthropic/claude-3-opus-20240229", "Claude Opus 3"),
    ]
    .map(|(id, label)| Model {
        id: id.into(),
        label: label.into(),
        reasoning: Vec::new(),
    });
    let offered = |in_use: &[&str]| {
        listed
            .iter()
            .enumerate()
            .filter_map(|(index, model)| (!model.repeats(&listed, in_use)).then_some(index))
            .collect::<Vec<_>>()
    };
    assert_eq!(offered(&[]), [0, 2, 4, 6, 7, 8, 9]);
    // The one in use is shown, in place of its alias.
    assert_eq!(
        offered(&["anthropic/claude-opus-4-5-20251101"]),
        [1, 2, 4, 6, 7, 8, 9]
    );
    assert_eq!(
        offered(&["anthropic/claude-sonnet-4-0"]),
        [0, 2, 4, 6, 7, 8, 9]
    );
    // An alias is never hidden for a date that isn't listed.
    assert!(!listed[0].repeats(&listed[..1], &["anthropic/claude-opus-4-5-20251101"]));
    let repeated: Vec<_> = listed
        .iter()
        .map(|model| model.repeated_alias(&listed))
        .collect();
    assert_eq!(
        repeated,
        [
            None,
            Some("anthropic/claude-opus-4-5"),
            None,
            Some("anthropic/claude-opus-4-1"),
            None,
            Some("anthropic/claude-sonnet-4-0"),
            None,
            None,
            None,
            None,
        ]
    );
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
