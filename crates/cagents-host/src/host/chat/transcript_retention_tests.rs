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
    assert!(hosted_transcript_sessions(&host).is_none());
    state.set_publishing_startup(true);
    drop(state);
    assert!(hosted_transcript_sessions(&host).is_none());

    let mut state = host.lock().unwrap();
    state.set_publishing_startup(false);
    state.set_shutting_down(true);
    drop(state);
    assert!(hosted_transcript_sessions(&host).is_none());
}

#[test]
fn the_roster_includes_reserved_and_retained_start_identities() {
    let host = super::super::service::test_host();
    let mut state = host.lock().unwrap();
    for (provider, session_id) in [
        (Provider::Antigravity, Some(RESERVED)),
        (Provider::Claude, None),
        (Provider::Codex, Some("thread")),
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

    let (roster, _guard) = hosted_transcript_sessions(&host).unwrap();
    assert_eq!(roster.claude, ["requested".into(), "source".into()].into());
    assert_eq!(roster.codex, ["thread".into()].into());
    assert_eq!(
        roster.antigravity,
        [uuid::Uuid::try_parse(RESERVED).unwrap()].into()
    );
}

const RESERVED: &str = "00000000-0000-4000-8000-000000000001";
const CONFIRMED: &str = "00000000-0000-4000-8000-000000000002";

#[test]
fn a_terminal_handoff_defers_pruning_until_its_resolved_id_is_reserved() {
    let host = super::super::service::test_host();
    let proof = host.lock().unwrap().proof().clone();
    for initial in [None, Some("stale")] {
        let requested = session(Provider::Claude, initial);
        let mut claim = capacity::Reservation::new_with_source(
            &host,
            &requested,
            Some(&proof),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(hosted_transcript_sessions(&host).is_none());

        // Early failures release the fence without publishing any selector.
        drop(claim.take());
        assert!(hosted_transcript_sessions(&host).is_some());

        let mut claim = capacity::Reservation::new_with_source(
            &host,
            &requested,
            Some(&proof),
            None,
            None,
            false,
        )
        .unwrap();
        assert!(hosted_transcript_sessions(&host).is_none());
        let mut resolved = requested;
        resolved.launch.session_id = Some("resolved".into());
        capacity::Reservation::install(&mut claim, &host, &mut host.lock().unwrap(), &resolved)
            .unwrap();
        let (roster, guard) = hosted_transcript_sessions(&host).unwrap();
        assert_eq!(roster.claude, ["resolved".into()].into());
        drop(guard);
        drop(claim);
        assert!(
            hosted_transcript_sessions(&host)
                .unwrap()
                .0
                .claude
                .is_empty()
        );
    }
}

#[test]
fn the_antigravity_roster_keeps_both_session_ids_across_home_overrides() {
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
        let mut session = session(Provider::Antigravity, Some(RESERVED));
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
            Some(CONFIRMED.into()),
            |_| {},
        )
        .unwrap();
        let id = session.id;
        host.lock().unwrap().chats.insert(id, {
            let __exec_instance = uuid::Uuid::new_v4();
            let __session = session;
            let __handle = handle;
            let __stream = crate::host::chat::presentation::ChatStream::shared(
                __handle.clone(),
                __exec_instance,
                &__session,
                BTreeMap::new(),
                BTreeMap::new(),
            );
            Record {
                console_recipe: None,
                paired_terminal: None,
                source_process: None,
                completion_observed: false,
                stream: __stream,
            }
        });

        let (roster, mut guard) = crate::test_timing::wait_for("idle transcript roster", || {
            hosted_transcript_sessions(&host)
        });
        assert_eq!(
            roster.antigravity,
            [RESERVED, CONFIRMED]
                .map(|id| uuid::Uuid::try_parse(id).unwrap())
                .into()
        );
        let record = guard.chats.remove(&id).unwrap();
        drop(guard);
        drop(record);
    }
}
