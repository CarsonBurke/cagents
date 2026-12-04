use super::*;
use crate::chat::protocol::{Adapter, ProcessSpec, Step, TransportSpec};

fn session(provider: Provider, session_id: Option<&str>) -> Session {
    Session {
        id: TerminalId::new(),
        launch: chat::Launch {
            provider,
            recipe: crate::model::LaunchRecipe {
                program: "fixture".into(),
                arguments: Vec::new(),
                working_directory: "/var/tmp".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            session_id: session_id.map(str::to_owned),
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    }
}

#[test]
fn a_busy_or_unready_host_has_no_transcript_roster() {
    let host = super::super::service::test_host();
    let mut state = host.lock().unwrap();
    assert!(hosted_transcript_launches(&host).is_none());
    state.publishing_startup = true;
    drop(state);
    assert!(hosted_transcript_launches(&host).is_none());

    let mut state = host.lock().unwrap();
    state.publishing_startup = false;
    state.shutting_down = true;
    drop(state);
    assert!(hosted_transcript_launches(&host).is_none());
}

#[test]
fn the_roster_includes_reserved_and_retained_start_identities() {
    let host = super::super::service::test_host();
    let mut state = host.lock().unwrap();
    for (provider, session_id) in [
        (Provider::Antigravity, Some("reserved")),
        (Provider::Claude, None),
        (Provider::Codex, Some("irrelevant")),
    ] {
        let session = session(provider, session_id);
        state.chat_spawning.insert(session.id, session);
    }
    let source = session(Provider::Claude, Some("source"));
    let mut requested = source.clone();
    requested.launch.session_id = Some("requested".into());
    state.native_actor_startups.insert(
        source.id,
        retained_actor::Startup {
            local: true,
            owned_codex: None,
            source,
            requested,
            context: Default::default(),
            failed_close: None,
        },
    );
    drop(state);

    let (roster, _guard) = hosted_transcript_launches(&host).unwrap();
    let mut ids = roster
        .launches
        .iter()
        .map(|launch| launch.session_id.as_deref().unwrap())
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, ["requested", "reserved", "source"]);
    assert!(roster.antigravity_home_unknown);
}

#[test]
fn antigravity_roster_uses_the_actors_home_for_both_session_ids() {
    struct OfflineHistory;
    impl Adapter for OfflineHistory {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, _: chat::Command) -> Result<Step, String> {
            unreachable!("roster fixture does not issue commands")
        }
        fn receive(&mut self, _: serde_json::Value) -> Result<Step, String> {
            unreachable!("roster fixture has no provider")
        }
    }

    let host = super::super::service::test_host();
    let fixture = tempfile::tempdir().unwrap();
    let recorded_home = fixture.path().join("recorded");
    let effective_home = fixture.path().join("selected");
    for home in [Some(effective_home.to_str().unwrap()), None] {
        let mut session = session(Provider::Antigravity, Some("requested"));
        let launch = &mut session.launch;
        launch.recipe.working_directory = fixture.path().into();
        launch
            .recipe
            .environment
            .insert("HOME".into(), recorded_home.to_str().unwrap().into());
        launch.recipe.unset_environment.insert("HOME".into());
        let mut spec = ProcessSpec::from(&launch.recipe);
        spec.transport = TransportSpec::History;
        spec.unset_environment.remove("HOME");
        spec.environment = home
            .into_iter()
            .map(|home| ("HOME".into(), home.into()))
            .collect();
        let mut adapter = Box::new(OfflineHistory);
        let mut initial = adapter.initialize().unwrap();
        let store = chat::runtime::preflight(&spec, &mut initial).unwrap();
        let handle = Handle::start(
            spec,
            adapter,
            initial,
            store,
            Some("confirmed".into()),
            |_| {},
        )
        .unwrap();
        let id = session.id;
        host.lock().unwrap().chats.insert(
            id,
            Record {
                execution_instance: uuid::Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session,
                handle,
                source_process: None,
                subscribers: BTreeMap::new(),
                observations: BTreeMap::new(),
                completion_observed: false,
                returning_terminal: false,
            },
        );

        let (roster, mut guard) = hosted_transcript_launches(&host).unwrap();
        let ids = roster
            .launches
            .iter()
            .map(|launch| launch.session_id.as_deref().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["requested", "confirmed"]);
        for launch in roster.launches {
            assert_eq!(
                launch.recipe.environment.get("HOME").map(String::as_str),
                home
            );
            assert!(!launch.recipe.unset_environment.contains("HOME"));
        }
        let record = guard.chats.remove(&id).unwrap();
        drop(guard);
        drop(record);
    }
}
