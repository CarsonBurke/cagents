//! What a new agent starts with where its request doesn't say: the person's
//! choices for new chats, and never those of an agent that starts another.

use super::*;

#[test]
fn a_person_s_agent_starts_on_their_choices_and_an_agent_s_on_its_own_mode() {
    if isolated("host::agent_execution::tests::new_chat_defaults::a_person_s_agent_starts_on_their_choices_and_an_agent_s_on_its_own_mode").is_some()
    {
        return;
    }
    let (host, request, _) = fixture();
    let path = crate::instance::settings_path().unwrap();
    let mut settings = crate::settings::AppSettings::default();
    settings.set_chat_model_preference(Provider::Claude, Some("opus".into()), Some("high".into()));
    settings.set_chat_permission_mode(Provider::Claude, "acceptEdits");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    crate::settings::save(&path, &settings).unwrap();

    let start = |authority: &Authority, key: &str, unnamed| {
        let mut request = request.clone();
        let Destination::New(spec) = &mut request.destination else {
            unreachable!()
        };
        spec.provider = Provider::Claude;
        spec.model = None;
        spec.reasoning_effort = None;
        spec.permission_mode = None;
        let spec = spec.clone();
        request.idempotency_key = key.into();
        let started = start_new(&host, authority, &request, &spec, unnamed).unwrap();
        assert_eq!(
            settled(&host, started.accepted.run.id).state,
            State::Succeeded
        );
        started.accepted.agent
    };
    let named = |agent: &Agent| {
        (
            agent.spec.model.clone(),
            agent.spec.reasoning_effort.clone(),
            agent.spec.permission_mode.clone(),
        )
    };
    let person = Authority::default();
    let parent = start(&person, "chosen", Unnamed::Chosen);
    assert_eq!(
        named(&parent),
        (
            Some("opus".into()),
            Some("high".into()),
            Some("acceptEdits".into())
        )
    );
    // An older client's request keeps the provider's model, but no path
    // starts with more freedom than the person chose.
    let baseline = start(&person, "baseline", Unnamed::Provider);
    assert_eq!(named(&baseline), (None, None, Some("acceptEdits".into())));
    // A retry finds its agent, whatever the person has chosen since.
    settings.set_chat_permission_mode(Provider::Claude, "bypassPermissions");
    crate::settings::save(&path, &settings).unwrap();
    let again = start(&person, "chosen", Unnamed::Chosen);
    assert_eq!(again.id, parent.id);

    // An agent's agent takes that agent's mode, not the person's choices.
    let child = start(
        &agent_authority(&host, parent.id),
        "child",
        Unnamed::Chosen,
    );
    assert_eq!(named(&child), (None, None, Some("acceptEdits".into())));
}

#[test]
fn settings_that_cant_be_read_start_nothing_that_leaves_its_mode_to_them() {
    if isolated("host::agent_execution::tests::new_chat_defaults::settings_that_cant_be_read_start_nothing_that_leaves_its_mode_to_them").is_some() {
        return;
    }
    let (host, mut request, _) = fixture();
    let path = crate::instance::settings_path().unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "not = [settings").unwrap();
    let Destination::New(spec) = &mut request.destination else {
        unreachable!()
    };
    spec.permission_mode = None;
    let refusal = submit(&host, &Authority::default(), request)
        .map_err(String::from)
        .unwrap_err();
    assert!(refusal.contains("couldn't read its settings"), "{refusal}");
}
