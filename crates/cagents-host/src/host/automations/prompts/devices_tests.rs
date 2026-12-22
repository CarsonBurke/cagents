use super::{super::remote::tests::ask, *};
use crate::{
    agent_execution::Target,
    automations::{
        builtin::{self, PERMISSION_REVIEWER, PERMISSION_REVIEWER_ID},
        prompts::{Outcome, Verdict, VerdictKind},
    },
    device_trust::{LinkKey, Request as Trust},
    host::{
        SharedHost,
        agent_execution::{
            mailbox::devices::prove,
            tests::{fixture, isolated},
        },
        client::serve_fixture_user,
        model::{Registry, automation_prompts::Legacy},
    },
    model::ProjectKind,
    workspace_model::ModelEdit,
};
use std::{
    os::unix::net::UnixStream,
    path::Path,
    sync::{Arc, Mutex},
};

const MODULE: &str = "host::automations::prompts::devices::tests";
const DEVICE: &str = "desktop";

/// Links this computer to the device, which are one daemon here, and lets the
/// automations here answer its prompts.
fn link(host: &SharedHost) {
    let trust = trust::trust_path().unwrap();
    let (peer, key) = (Uuid::new_v4(), LinkKey::generate().unwrap());
    for request in [
        Trust::RegisterPeer {
            peer,
            label: "laptop".into(),
            key: key.clone(),
        },
        Trust::SaveLink {
            device: DEVICE.into(),
            peer,
            key,
            agents_allowed: false,
        },
    ] {
        trust::process_at(&trust, request).unwrap();
    }
    assert!(
        trust::sign_relay(DEVICE, &[0; 32], Purpose::Prompts).is_err(),
        "off until a person allows it"
    );
    allow(host, true);
    assert!(
        trust::sign_relay(DEVICE, &[0; 32], Purpose::Mail).is_err(),
        "agents stay denied"
    );
}

/// Lets the automations here answer the device's prompts, or stops them.
fn allow(host: &SharedHost, allowed: bool) {
    let request = crate::automations::Request::SetPromptDevice {
        device: DEVICE.into(),
        allowed,
    };
    let crate::automations::Response::PromptDevices(devices) =
        super::super::process(host, request).unwrap()
    else {
        panic!("the devices")
    };
    assert_eq!(devices[0].allowed, allowed);
}

fn connect(host: &SharedHost, client: u64) -> ControlClient {
    let (stream, peer) = UnixStream::pair().unwrap();
    let host = host.clone();
    std::thread::spawn(move || serve_fixture_user(peer, client, host));
    let client = ControlClient::from_stream(stream).unwrap();
    match prove(client, DEVICE, Purpose::Prompts, Instant::now() + REQUEST) {
        Ok((client, _)) => client,
        Err(failure) => panic!("this computer proves itself: {failure}"),
    }
}

/// This computer's own store, in which the Permission reviewer is on.
fn here(directory: &Path) -> agent_execution::SharedRegistry {
    let mut registry = Registry::at(&directory.join("here.sqlite3")).unwrap();
    let repository = directory.join("project");
    registry
        .apply(&ModelEdit::OpenProject {
            repository: repository.clone(),
            name: "Prompts".into(),
            kind: ProjectKind::Folder,
        })
        .unwrap();
    let target = Target {
        repository: repository.clone(),
        directory: repository,
        placement: None,
    };
    registry
        .add_builtin(
            PERMISSION_REVIEWER_ID,
            builtin::default(PERMISSION_REVIEWER, target).unwrap(),
            crate::automations::DirectoryIdentity {
                device: 1,
                inode: 1,
            },
            Legacy {
                enabled: true,
                ..Legacy::default()
            },
            100,
        )
        .unwrap();
    Arc::new(Mutex::new(registry))
}

fn decider() -> Decider {
    Decider {
        automation: PERMISSION_REVIEWER_ID,
        name: "Permission reviewer".into(),
    }
}

/// An approval of the prompt `key` names, decided at `revision`.
fn approval(devices: &Devices, key: &Key, revision: u64) -> PendingAnswer {
    let context = devices.context(key, "P1".into()).unwrap();
    let by = By {
        automation: PERMISSION_REVIEWER_ID,
        firing: None,
        agent: None,
    };
    PendingAnswer {
        key: key.clone(),
        answer: None,
        verdict: Verdict {
            reference: "P1".into(),
            decision: VerdictKind::Answer,
            action: Some("allow".into()),
            answers: Vec::new(),
            reason: "It only runs the tests".into(),
        },
        decision: super::super::decision(key, &context.request, by, 1),
        expected: context.request,
        revision,
        name: "Permission reviewer".into(),
        sent: false,
    }
}

#[test]
fn a_devices_prompt_is_decided_here_and_answered_there() {
    let name = format!("{MODULE}::a_devices_prompt_is_decided_here_and_answered_there");
    if isolated(&name).is_some() {
        return;
    }
    let (device, mut submit, path) = fixture();
    let directory = path.parent().unwrap();
    submit.prompt = "ASK_PERMISSION to fix the parser".into();
    let session = ask(&device, submit.clone());
    link(&device);
    let local = here(directory);
    let revision = local.lock().unwrap().prompt_answerers().unwrap()[0].revision;
    let decided = || {
        local
            .lock()
            .unwrap()
            .prompt_decisions(None, None, 10)
            .unwrap()
    };
    let devices = Devices::default();
    devices.only(&[DEVICE.into()]);
    let mut client = connect(&device, 81);
    let mut seen = None;
    let look = |client: &mut ControlClient, seen: &mut Option<String>| {
        assert!(
            devices
                .look(DEVICE, client, seen, decider())
                .unwrap_or_else(|failure| panic!("the device gives its prompts: {failure}"))
        );
        devices
            .waiting(|_, _| true)
            .into_iter()
            .map(|(key, _)| key)
            .collect::<Vec<_>>()
    };

    let waiting = look(&mut client, &mut seen);
    let [first] = waiting.as_slice() else {
        panic!("{waiting:?}")
    };
    assert_eq!(first.session, session);
    assert!(
        devices.waiting(|_, _| false).is_empty(),
        "nothing new is decided for a device out of reach"
    );
    let told = devices.context(first, "P1".into()).unwrap();
    assert!(
        crate::automations::prompts::input(&[told]).contains("Computer: desktop"),
        "the run is told where the session is"
    );

    // Its first reply is lost, so it is sent twice, and applied once.
    let answer = approval(&devices, first, revision);
    for _ in 0..2 {
        assert!(devices.answer(answer.clone()).is_none());
        if let Err(failure) = devices.tell(&local, DEVICE, &mut client) {
            panic!("the device takes the decision: {failure}");
        }
    }
    let [decision] = <[Decision; 1]>::try_from(decided()).unwrap();
    assert_eq!(decision.outcome, Outcome::Approved);
    assert_eq!(decision.device.as_deref(), Some(DEVICE));
    assert_eq!(decision.session, session);
    assert_eq!(decision.reason, "It only runs the tests");
    assert!(devices.waiting(|_, _| true).is_empty());

    // Sent before to a device that restarted since, and so forgot whether it
    // applied it.
    let mut forgotten = answer;
    forgotten.sent = true;
    forgotten.decision.id = Uuid::new_v4();
    assert!(devices.answer(forgotten.clone()).is_none());
    if let Err(failure) = devices.tell(&local, DEVICE, &mut client) {
        panic!("the device takes the decision: {failure}");
    }
    let unheard = decided()
        .into_iter()
        .find(|decision| decision.id == forgotten.decision.id)
        .unwrap();
    assert_eq!(unheard.outcome, Outcome::Failed);
    assert_eq!(unheard.reason, super::super::UNHEARD);

    // One the automation was edited over isn't sent, and stays the person's
    // once the device is told so.
    submit.idempotency_key = "second".into();
    ask(&device, submit);
    let waiting = look(&mut client, &mut seen);
    let [second] = waiting.as_slice() else {
        panic!("{waiting:?}")
    };
    assert!(
        devices
            .answer(approval(&devices, second, revision + 1))
            .is_none()
    );
    devices.leave(|_, _| true);
    if let Err(failure) = devices.tell(&local, DEVICE, &mut client) {
        panic!("the device is told: {failure}");
    }
    assert!(
        decided()
            .iter()
            .any(|decision| decision.outcome == Outcome::Withdrawn)
    );
    assert_eq!(
        devices.waiting(|_, _| true).len(),
        1,
        "no decision for it is on its way, but the device wasn't told"
    );
    devices.leave(|_, _| true);
    if let Err(failure) = devices.tell(&local, DEVICE, &mut client) {
        panic!("the device is told: {failure}");
    }
    assert!(look(&mut client, &mut seen).is_empty());
    assert_eq!(super::super::waiting(&device).len(), 1);
}

#[test]
fn a_decision_waits_out_a_stopping_device_but_not_the_person_stopping_it() {
    let name =
        format!("{MODULE}::a_decision_waits_out_a_stopping_device_but_not_the_person_stopping_it");
    if isolated(&name).is_some() {
        return;
    }
    let (device, mut submit, path) = fixture();
    submit.prompt = "ASK_PERMISSION to fix the parser".into();
    ask(&device, submit.clone());
    link(&device);
    let local = here(path.parent().unwrap());
    let revision = local.lock().unwrap().prompt_answerers().unwrap()[0].revision;
    let devices = Devices::default();
    devices.only(&[DEVICE.into()]);
    let decide = |client: &mut ControlClient| {
        assert!(matches!(
            devices.look(DEVICE, client, &mut None, decider()),
            Ok(true)
        ));
        let waiting = devices.waiting(|_, _| true);
        let [(key, _)] = waiting.as_slice() else {
            panic!("{waiting:?}")
        };
        assert!(devices.answer(approval(&devices, key, revision)).is_none());
    };

    let mut client = connect(&device, 81);
    decide(&mut client);
    device.lock().unwrap().set_shutting_down(true);
    assert!(devices.tell(&local, DEVICE, &mut client).is_err());
    let decisions = || {
        local
            .lock()
            .unwrap()
            .prompt_decisions(None, None, 10)
            .unwrap()
    };
    assert!(decisions().is_empty(), "nothing came of it yet");
    assert!(
        !devices.next_answer(DEVICE).unwrap().sent,
        "a refusal leaves no doubt that it wasn't used"
    );
    device.lock().unwrap().set_shutting_down(false);
    let mut client = connect(&device, 82);
    if let Err(failure) = devices.tell(&local, DEVICE, &mut client) {
        panic!("the device takes the decision once it is back: {failure}");
    }
    assert_eq!(decisions()[0].outcome, Outcome::Approved);

    submit.idempotency_key = "second".into();
    ask(&device, submit);
    decide(&mut client);
    allow(&device, false);
    let [untold] = <[PendingAnswer; 1]>::try_from(devices.links_changed())
        .map_err(|untold| untold.len())
        .unwrap();
    assert_eq!(untold.withdrawn().outcome, Outcome::Withdrawn);
    assert!(devices.tell(&local, DEVICE, &mut client).is_ok());
    assert_eq!(decisions().len(), 1);
    assert_eq!(super::super::waiting(&device).len(), 1);
}

#[test]
fn what_a_device_no_longer_watched_was_to_be_told_is_given_back() {
    let devices = Devices::default();
    devices.only(&[DEVICE.into()]);
    let offer = Offer {
        session: crate::model::TerminalId::new(),
        digest: "d1".into(),
        prompt: PromptContext {
            reference: String::new(),
            device: None,
            request: chat::Request {
                kind: chat::RequestKind::Approval,
                id: "r1".into(),
                title: "Push".into(),
                description: String::new(),
                fields: Vec::new(),
                actions: Vec::new(),
            },
            provider: crate::agent::Provider::Claude,
            directory: "/work".into(),
            permission_mode: None,
            title: None,
            task: None,
            transcript: String::new(),
        },
    };
    let key = Key::on(DEVICE, &offer);
    devices.offered(DEVICE, vec![offer]);
    let answer = approval(&devices, &key, 1);
    assert!(devices.answer(answer.clone()).is_none());
    // No longer allowed: what was decided can't be given any more.
    let [untold] = <[PendingAnswer; 1]>::try_from(devices.only(&[]))
        .map_err(|untold| untold.len())
        .unwrap();
    assert_eq!(untold.key, key);
    assert_eq!(untold.withdrawn().outcome, Outcome::Withdrawn);
    assert!(devices.answer(answer).is_some());
    assert!(devices.waiting(|_, _| true).is_empty());
}
