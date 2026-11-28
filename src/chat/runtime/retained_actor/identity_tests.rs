//! Prepared identity is an adapter selection, separate from argv parsing and
//! from provider-confirmed history identity.
use super::*;

fn source() -> (tempfile::TempDir, chat::Session) {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    std::fs::create_dir(directory.path().join("claude")).unwrap();
    let mut source = fixture_source();
    source.launch.recipe.working_directory = directory.path().into();
    source.launch.recipe.environment = BTreeMap::from([
        (
            "HOME".into(),
            directory.path().to_string_lossy().into_owned(),
        ),
        (
            "CLAUDE_CONFIG_DIR".into(),
            directory
                .path()
                .join("claude")
                .to_string_lossy()
                .into_owned(),
        ),
    ]);
    (directory, source)
}

#[test]
fn original_adapter_identity_preserves_option_values_and_fresh_mode() {
    let (_directory, mut source) = source();
    // This is a valid option value, despite looking like an identity flag.
    source.launch.recipe.arguments = vec!["--system-prompt".into(), "--session-id".into()];
    let (spec, adapter) = chat::protocol::create(&source.launch).unwrap();
    let prepared = adapter.prepared_launch_identity().unwrap();
    let selected = serde_json::to_value(&prepared).unwrap();
    assert_eq!(selected["resumed"], false);
    assert_eq!(
        spec.arguments.last().unwrap(),
        &format!("--session-id={}", selected["session_id"].as_str().unwrap())
    );
    let (rebuilt, mut adapter) =
        chat::protocol::claude::create_prepared(&source.launch, prepared, None).unwrap();
    assert_eq!(rebuilt.arguments, spec.arguments);
    assert!(source.launch.session_id.is_none());
    assert!(
        !adapter
            .initialize()
            .unwrap()
            .events
            .iter()
            .any(|event| matches!(event, chat::Event::Session { .. }))
    );
}

#[test]
fn helper_refuses_prepared_identity_with_wrong_launch_mode_or_resume_id() {
    let (_directory, source) = source();
    let prepared = chat::protocol::create(&source.launch)
        .unwrap()
        .1
        .prepared_launch_identity()
        .unwrap();
    let selected = serde_json::to_value(&prepared).unwrap();
    let mut wrong_mode = selected.clone();
    wrong_mode["resumed"] = serde_json::json!(true);
    assert!(
        chat::protocol::claude::create_prepared(
            &source.launch,
            serde_json::from_value(wrong_mode).unwrap(),
            None,
        )
        .is_err()
    );
    let mut resumed = source.launch.clone();
    resumed.session_id = Some(uuid::Uuid::new_v4().to_string());
    let mut wrong_resume = selected.clone();
    wrong_resume["resumed"] = serde_json::json!(true);
    assert!(
        chat::protocol::claude::create_prepared(
            &resumed,
            serde_json::from_value(wrong_resume).unwrap(),
            None,
        )
        .is_err()
    );
    let mut malformed = selected;
    malformed["session_id"] = serde_json::json!("latest");
    assert!(
        chat::protocol::claude::create_prepared(
            &source.launch,
            serde_json::from_value(malformed).unwrap(),
            None,
        )
        .is_err()
    );
}

#[test]
fn helper_checks_the_prepared_home_again_before_opening_history() {
    let (directory, mut source) = source();
    let home = directory.path().join("claude");
    let alias = directory.path().join("account");
    let replacement = directory.path().join("replacement");
    std::fs::create_dir(&replacement).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let conversation = uuid::Uuid::new_v4().to_string();
    let project: String = directory
        .path()
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let history = home.join("projects").join(&project);
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(history.join(format!("{conversation}.jsonl")), "").unwrap();
    source.launch.session_id = Some(conversation);
    source
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), alias.to_str().unwrap().into());
    let scope = crate::account::scope::LaunchAccountScope::resolve(
        source.launch.provider,
        directory.path(),
        |name| source.launch.recipe.environment.get(name).map(Into::into),
    )
    .unwrap();
    let (_, adapter) = chat::protocol::create_for_claude_resume(&source.launch, &scope).unwrap();
    let prepared = adapter.prepared_launch_identity().unwrap();
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(&replacement, &alias).unwrap();

    let Err(refusal) =
        chat::protocol::claude::create_prepared(&source.launch, prepared, Some(&scope))
    else {
        panic!("the retained helper accepted the replacement Claude account home");
    };
    assert!(refusal.contains("account home changed after Resume"));
}
