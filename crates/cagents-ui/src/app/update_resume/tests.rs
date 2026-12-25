use super::*;
use crate::agent::Provider;
use crate::app::chat_ui::tests::{held, live_chat_for_provider, sent, submit, write};
use crate::update::UpdatePhase;
use crate::update::in_flight::{Fate, Task as InFlightTask};

pub(super) fn session_id(app: &Cagents, card: CardId) -> TerminalId {
    match app.card_state(card).map(|state| &state.kind) {
        Some(CardKind::Chat(session)) => session.id,
        _ => panic!("the card holds a chat"),
    }
}

pub(super) fn outcome(id: TerminalId, fate: Fate, work: impl FnOnce(&mut InFlight)) -> Outcome {
    let mut recorded = InFlight {
        id,
        ..InFlight::default()
    };
    work(&mut recorded);
    Outcome {
        resume: Default::default(),
        work: recorded,
        resume_point: None,
        resume_unverified: false,
        label: "Recorded label".into(),
        fate,
    }
}

pub(super) fn job(phase: UpdatePhase, in_flight: Vec<Outcome>) -> UpdateJob {
    UpdateJob {
        id: "update-1".into(),
        version: "1.2.3".into(),
        phase,
        message: String::new(),
        log_path: PathBuf::new(),
        confirmation: None,
        refusal: None,
        in_flight,
        recorded_by: None,
    }
}

/// Takes `job` in, as a window's status poll does, with `handled` as the
/// shared record's answer.
pub(super) fn offer(app: &mut Cagents, job: &UpdateJob, handled: &[TerminalId]) {
    drop(app.offer_update_resume(job));
    drop(app.update_update_resume(Action::Loaded(job.id.clone(), Ok(handled.to_vec()))));
}

fn handled(app: &Cagents) -> Vec<TerminalId> {
    app.update_resume
        .stopped
        .iter()
        .flat_map(|stopped| stopped.handled.clone().unwrap())
        .collect()
}

/// A window that records the offer with the others.
fn shared(app: &mut Cagents) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    app.update_resume.store = Some(Arc::new(UpdateResumeStore::at(
        directory.path().join("update-resume.sqlite3"),
    )));
    directory
}

fn offered(app: &Cagents) -> Vec<TerminalId> {
    app.offered_here().map(|outcome| outcome.work.id).collect()
}

fn subagent(id: &str, name: &str) -> InFlightTask {
    InFlightTask {
        id: id.into(),
        kind: TaskKind::Subagent,
        name: name.into(),
        waiting: false,
    }
}

#[test]
fn a_known_update_loss_without_a_verified_conversation_has_no_resume_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("paused"));
    let mut paused = outcome(session_id(&app, card), Fate::Stopped, |work| {
        work.turn = true;
    });
    paused.resume_unverified = true;

    offer(&mut app, &job(UpdatePhase::Complete, vec![paused]), &[]);

    assert!(offered(&app).is_empty());
}

#[test]
fn only_work_the_update_stopped_is_offered_and_only_here() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let restarted = live_chat_for_provider(&mut app, Provider::Codex, Some("restarted"));
    let continued = live_chat_for_provider(&mut app, Provider::Claude, Some("continued"));
    let interrupted = live_chat_for_provider(&mut app, Provider::Claude, Some("interrupted"));
    let elsewhere = TerminalId::new();
    let in_flight = vec![
        outcome(session_id(&app, restarted), Fate::Restarted, |work| {
            work.tasks.push(subagent("child", "Worker"));
        }),
        outcome(session_id(&app, continued), Fate::Continued, |work| {
            work.turn = true;
        }),
        outcome(session_id(&app, interrupted), Fate::Interrupted, |work| {
            work.turn = true;
        }),
        outcome(elsewhere, Fate::Stopped, |work| work.turn = true),
    ];
    // A review still running has nothing to offer yet.
    offer(
        &mut app,
        &job(UpdatePhase::Installing, in_flight.clone()),
        &[],
    );
    assert!(offered(&app).is_empty());
    offer(&mut app, &job(UpdatePhase::Complete, in_flight), &[]);
    assert_eq!(
        offered(&app),
        vec![session_id(&app, restarted), session_id(&app, interrupted)],
        "work that survived, and a chat another window holds, are not offered here"
    );
}

#[test]
fn resuming_asks_the_conversation_to_carry_on_once_per_update() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("resumed"));
    let other = live_chat_for_provider(&mut app, Provider::Claude, Some("other"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![
            outcome(id, Fate::Restarted, |work| {
                work.turn = true;
                work.tasks.push(subagent("toolu_agent", "Review the diff"));
            }),
            outcome(session_id(&app, other), Fate::Interrupted, |work| {
                work.turn = true;
            }),
        ],
    );
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let message = sent(&app, card).expect("the resumed conversation is sent the message");
    assert!(
        message.contains("- subagent \"Review the diff\"\n") && !message.contains("toolu_agent"),
        "{message}"
    );
    assert!(
        message.contains("carry on from where you left off"),
        "{message}"
    );
    assert_eq!(sent(&app, other), None, "only the one resumed is asked");
    assert_eq!(held(&app, other), None);
    assert_eq!(offered(&app), vec![session_id(&app, other)]);
    // The same update polled again does not offer it twice.
    drop(app.offer_update_resume(&update));
    assert_eq!(offered(&app), vec![session_id(&app, other)]);
    // Nor does a window opened later, which reads the shared record.
    assert_eq!(handled(&app), vec![id]);
    app.update_resume = State::default();
    offer(&mut app, &update, &[id]);
    assert_eq!(offered(&app), vec![session_id(&app, other)]);
    // A later update offers afresh.
    let mut later = update.clone();
    later.id = "update-2".into();
    offer(&mut app, &later, &[]);
    assert_eq!(offered(&app).len(), 2);
}

/// One conversation can show in two windows. Each asks the shared record
/// before sending, and only the first to take it off the offer resumes it.
#[test]
fn a_conversation_resumed_in_another_window_is_not_resumed_again() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("both-windows"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);

    drop(app.update_update_resume(Action::Resume(id)));
    assert!(offered(&app).is_empty(), "the row goes at once");
    assert_eq!(
        sent(&app, card),
        None,
        "nothing goes before the record answers"
    );
    let Some(resume) = taken_request(&mut app, id) else {
        panic!("the resume waits on the record");
    };
    // The other window took it first.
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume.clone()],
        Ok(Taken {
            first: Vec::new(),
            handled: vec![id],
        }),
    )));
    assert_eq!(sent(&app, card), None);
    assert_eq!(held(&app, card), None);
    assert!(offered(&app).is_empty());
    assert!(app.update_resume.taking.is_empty());
    let notice = app.status.as_ref().map(|notice| notice.message.clone());
    assert!(
        notice.as_deref().is_some_and(
            |notice| notice.ends_with(" was already resumed or dismissed in another window.")
        ),
        "{notice:?}"
    );

    // Asked again with the record saying this window is first, it is sent.
    app.update_resume = State::default();
    let _record = shared(&mut app);
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let resume = taken_request(&mut app, id).unwrap();
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume],
        Ok(Taken {
            first: vec![id],
            handled: vec![id],
        }),
    )));
    assert!(sent(&app, card).is_some_and(|message| message.contains("carry on")));
    assert_eq!(handled(&app), vec![id]);
}

/// The request a Resume made of the shared record, as it would come back.
fn taken_request(app: &mut Cagents, id: TerminalId) -> Option<Resume> {
    app.update_resume.taking.contains(&id).then(|| {
        let outcome = app
            .update_resume
            .offers
            .iter()
            .find(|outcome| outcome.work.id == id)
            .unwrap()
            .clone();
        Resume {
            id,
            prompt: continue_prompt(&outcome.work),
            label: app.offer_label(&outcome),
            point: outcome.resume_point,
            advanced: false,
        }
    })
}

/// A conversation that stopped taking messages while the record was asked
/// goes back on offer, here and for the other windows.
#[test]
fn a_resume_refused_after_the_record_answered_goes_back_on_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("refused-late"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let resume = taken_request(&mut app, id).unwrap();
    // Its conversation went away while the record was asked.
    app.cards.remove(&card);
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume],
        Ok(Taken {
            first: vec![id],
            handled: vec![id],
        }),
    )));
    assert!(app.status.is_some(), "the notice says it was not resumed");
    assert_eq!(handled(&app), Vec::<TerminalId>::new());
    assert_eq!(
        app.update_resume
            .offers
            .iter()
            .map(|outcome| outcome.work.id)
            .collect::<Vec<_>>(),
        vec![id]
    );
}

/// Without the shared record's answer this window can't know whether
/// another already sent the same message, so it sends nothing and keeps
/// the row to try again.
#[test]
fn a_record_that_cannot_be_asked_resumes_nothing() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("unrecorded"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let resume = taken_request(&mut app, id).unwrap();
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume],
        Err("database is locked".into()),
    )));
    assert_eq!(sent(&app, card), None);
    assert_eq!(held(&app, card), None);
    assert_eq!(offered(&app), vec![id], "it stays on offer");
    assert!(app.update_resume.taking.is_empty());
    let notice = app.status.as_ref().map(|notice| notice.message.clone());
    assert!(
        notice
            .as_deref()
            .is_some_and(|notice| notice.starts_with("Couldn't check whether another window")),
        "{notice:?}"
    );
}

/// A reader who writes to the conversation while the record is asked has
/// carried it on themselves; the message about stopped work is not sent
/// after theirs.
#[test]
fn writing_while_the_record_is_asked_cancels_the_resume() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("raced"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let resume = taken_request(&mut app, id).unwrap();
    write(&mut app, card, "Where were we?");
    submit(&mut app, card);
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume],
        Ok(Taken {
            first: vec![id],
            handled: vec![id],
        }),
    )));
    assert_eq!(sent(&app, card).as_deref(), Some("Where were we?"));
    assert_eq!(held(&app, card), None, "nothing else waits to go");
    assert!(app.update_resume.taking.is_empty());
    assert!(offered(&app).is_empty());
}

/// Another Resume's answer can take a row off the offer while its own
/// answer is still on the way; writing to it then still cancels its resume.
#[test]
fn writing_cancels_a_resume_another_answer_already_took_off_the_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let first = live_chat_for_provider(&mut app, Provider::Claude, Some("first"));
    let second = live_chat_for_provider(&mut app, Provider::Claude, Some("second"));
    let (a, b) = (session_id(&app, first), session_id(&app, second));
    let update = job(
        UpdatePhase::Complete,
        vec![
            outcome(a, Fate::Interrupted, |work| work.turn = true),
            outcome(b, Fate::Interrupted, |work| work.turn = true),
        ],
    );
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::Resume(a)));
    let resume_a = taken_request(&mut app, a).unwrap();
    drop(app.update_update_resume(Action::Resume(b)));
    let resume_b = taken_request(&mut app, b).unwrap();
    // B's answer comes first and already records A's claim.
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume_b],
        Ok(Taken {
            first: vec![b],
            handled: vec![a, b],
        }),
    )));
    assert!(app.update_resume.offers.is_empty());
    write(&mut app, first, "Where were we?");
    submit(&mut app, first);
    drop(app.update_update_resume(Action::Taken(
        update.id.clone(),
        vec![resume_a],
        Ok(Taken {
            first: vec![a],
            handled: vec![a, b],
        }),
    )));
    assert_eq!(sent(&app, first).as_deref(), Some("Where were we?"));
    assert_eq!(held(&app, first), None, "nothing else waits to go");
    assert!(sent(&app, second).is_some_and(|message| message.contains("carry on")));
    assert!(app.update_resume.taking.is_empty());
}

#[test]
fn the_message_names_tasks_as_their_provider_did_and_counts_the_unnamed() {
    let mut work = InFlight {
        id: TerminalId::new(),
        turn: true,
        ..InFlight::default()
    };
    work.tasks.push(subagent("toolu_named", "Review the diff"));
    work.tasks.push(subagent("toolu_unnamed_1", ""));
    work.tasks.push(subagent("toolu_unnamed_2", " "));
    work.tasks.push(InFlightTask {
        id: "bash_7".into(),
        kind: TaskKind::Command,
        name: String::new(),
        waiting: false,
    });
    let message = continue_prompt(&work);
    assert!(message.starts_with(crate::chat::RESUME_STOPPED_WORK));
    assert!(
        !message.contains("toolu_") && !message.contains("bash_7"),
        "{message}"
    );
    assert!(
        message.contains(
            "- your turn in progress\n- subagent \"Review the diff\"\n- 2 subagents\n- 1 background command\n"
        ),
        "{message}"
    );
}

#[test]
fn resume_all_asks_every_conversation_listed() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    // More than the six rows shown.
    let cards: Vec<_> = ["one", "two", "three", "four", "five", "six", "seven"]
        .into_iter()
        .map(|name| live_chat_for_provider(&mut app, Provider::Claude, Some(name)))
        .collect();
    let in_flight = cards
        .iter()
        .map(|card| {
            outcome(session_id(&app, *card), Fate::Interrupted, |work| {
                work.turn = true
            })
        })
        .collect();
    offer(&mut app, &job(UpdatePhase::Complete, in_flight), &[]);
    drop(app.update_update_resume(Action::ResumeAll));
    for card in cards {
        assert!(sent(&app, card).is_some());
    }
    assert!(offered(&app).is_empty());
}

#[test]
fn a_dismissed_offer_stays_dismissed_for_that_update() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("dismissed"));
    let id = session_id(&app, card);
    let elsewhere = TerminalId::new();
    let update = job(
        UpdatePhase::Failed,
        vec![
            outcome(id, Fate::Stopped, |work| work.turn = true),
            outcome(elsewhere, Fate::Stopped, |work| work.turn = true),
        ],
    );
    offer(&mut app, &update, &[]);
    assert_eq!(offered(&app), vec![id]);
    drop(app.update_update_resume(Action::Dismiss));
    assert!(offered(&app).is_empty());
    assert_eq!(sent(&app, card), None, "dismissing sends nothing");
    assert_eq!(held(&app, card), None);
    // Only what this window showed is dismissed: the window holding the
    // other conversation still offers it.
    assert_eq!(handled(&app), vec![id]);
    app.update_resume = State::default();
    offer(&mut app, &update, &[id]);
    assert!(offered(&app).is_empty());
    assert_eq!(
        app.update_resume
            .offers
            .iter()
            .map(|outcome| outcome.work.id)
            .collect::<Vec<_>>(),
        vec![elsewhere]
    );
}

#[test]
fn writing_to_a_conversation_takes_it_off_the_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("by-hand"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);
    assert_eq!(offered(&app), vec![id]);
    write(&mut app, card, "Where were we?");
    submit(&mut app, card);
    assert_eq!(sent(&app, card).as_deref(), Some("Where were we?"));
    assert!(offered(&app).is_empty(), "their own message carries it on");
    assert_eq!(handled(&app), vec![id]);
}

#[test]
fn an_unreadable_record_still_makes_the_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("unreadable"));
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(session_id(&app, card), Fate::Ended, |work| {
            work.queued.push("queued-1".into());
        })],
    );
    drop(app.offer_update_resume(&update));
    assert!(
        offered(&app).is_empty(),
        "nothing is offered before it is read"
    );
    drop(app.update_update_resume(Action::Loaded(
        update.id.clone(),
        Err("database is locked".into()),
    )));
    assert_eq!(offered(&app).len(), 1);
}

#[test]
fn the_message_does_not_claim_queued_messages_were_undelivered() {
    let message = |count: usize| {
        continue_prompt(&InFlight {
            id: TerminalId::new(),
            queued: (0..count).map(|index| format!("queued-{index}")).collect(),
            ..InFlight::default()
        })
    };
    assert!(!message(0).contains("queued"));
    assert!(message(1).contains("\n- 1 queued message, which you may not have received\n"));
    assert!(
        message(2).contains("\n- 2 queued messages, some of which you may not have received\n")
    );
}

#[test]
fn rows_say_what_stopped_in_plain_words() {
    let id = TerminalId::new();
    let work = |edit: fn(&mut InFlight)| {
        let mut work = InFlight {
            id,
            ..InFlight::default()
        };
        edit(&mut work);
        summary(&work)
    };
    assert_eq!(work(|work| work.turn = true), "Stopped a reply in progress");
    assert_eq!(
        work(|work| {
            work.turn = true;
            work.tasks.push(subagent("a", "A"));
            work.tasks.push(InFlightTask {
                id: "bash-1".into(),
                kind: TaskKind::Command,
                name: "cargo test".into(),
                waiting: false,
            });
        }),
        "Stopped a reply in progress, 1 subagent and 1 background task"
    );
    assert_eq!(
        work(|work| {
            work.tasks.push(subagent("a", "A"));
            work.unlisted = 3;
        }),
        "Stopped 1 subagent and 3 other items"
    );
    assert_eq!(
        work(|work| {
            work.tasks.push(subagent("a", "A"));
            work.tasks.push(subagent("b", "B"));
        }),
        "Stopped 2 subagents"
    );
    assert_eq!(
        work(|work| work.queued.push("q".into())),
        "1 message was still queued"
    );
    assert_eq!(
        work(|work| {
            work.turn = true;
            work.queued.push("q".into());
            work.queued.push("r".into());
        }),
        "Stopped a reply in progress; 2 messages were still queued"
    );
}

#[test]
fn the_notice_names_every_conversation_that_could_not_be_resumed() {
    let labels = |names: &[&str]| {
        names
            .iter()
            .map(|name| (*name).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        refused_notice(&labels(&["login"])),
        "login can't take a message right now, so it wasn't resumed."
    );
    assert_eq!(
        refused_notice(&labels(&["login", "ci", "notes"])),
        "login, ci and notes can't take a message right now, so they weren't resumed."
    );
}

const RESUME_SESSION: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5b";
const BEFORE_INPUT: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5c";
const AFTER_INPUT: &str = "d1ffb0e0-d588-478a-94e4-be7d954d3c5d";

fn anchored_outcome(id: TerminalId) -> Outcome {
    let mut outcome = outcome(id, Fate::Stopped, |work| work.turn = true);
    outcome.resume_point = Some(
        serde_json::from_value(serde_json::json!({
            "provider": Provider::Claude, "session": RESUME_SESSION, "turn": BEFORE_INPUT,
        }))
        .unwrap(),
    );
    outcome
}

fn reply(task: Task<Message>) -> Action {
    use cosmic::iced::futures::StreamExt;

    let mut stream = cosmic::iced::runtime::task::into_stream(task).expect("update task");
    let executor = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    match executor.block_on(stream.next()) {
        Some(cosmic::iced::runtime::Action::Output(cosmic::Action::App(
            Message::UpdateResume(action),
        ))) => action,
        _ => panic!("expected an update resume reply"),
    }
}

fn write_resume_input(file: &mut std::fs::File, uuid: &str) {
    use std::io::Write;

    writeln!(
        file,
        "{}",
        serde_json::json!({
            "type": "user", "sessionId": RESUME_SESSION, "uuid": uuid,
            "message": {"role": "user", "content": "Proceed with the plan."}
        })
    )
    .unwrap();
}

#[test]
fn saved_provider_history_is_checked_before_showing_claiming_and_sending() {
    #[derive(PartialEq, Eq)]
    enum Continued {
        Offer,
        Claim,
        Dispatch,
        Never,
    }
    for when in [
        Continued::Offer,
        Continued::Claim,
        Continued::Dispatch,
        Continued::Never,
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let card = live_chat_for_provider(&mut app, Provider::Claude, Some(RESUME_SESSION));
        let id = session_id(&app, card);
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let CardKind::Chat(session) = &mut app.card_state_mut(card).unwrap().kind else {
            panic!("the pane is a chat");
        };
        session.launch.recipe.working_directory = root.clone();
        session.launch.recipe.environment =
            [("HOME".to_owned(), root.to_str().unwrap().to_owned())].into();

        let launch = session.launch.clone();
        let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
            panic!("the pane has a chat runtime");
        };
        runtime.session.launch = launch;

        let project = root.join(".claude/projects").join(
            root.to_str()
                .unwrap()
                .replace(|ch: char| !ch.is_ascii_alphanumeric(), "-"),
        );
        std::fs::create_dir_all(&project).unwrap();
        let mut history =
            std::fs::File::create(project.join(format!("{RESUME_SESSION}.jsonl"))).unwrap();
        write_resume_input(&mut history, BEFORE_INPUT);
        if when == Continued::Offer {
            write_resume_input(&mut history, AFTER_INPUT);
        }

        let update = job(UpdatePhase::Complete, vec![anchored_outcome(id)]);
        let read = app.offer_update_resume(&update);
        assert!(
            offered(&app).is_empty(),
            "a provider-history read is pending"
        );
        drop(app.update_update_resume(reply(read)));

        if when == Continued::Offer {
            assert!(offered(&app).is_empty(), "the provider already advanced");
        } else {
            assert_eq!(offered(&app), vec![id]);
            if when == Continued::Claim {
                write_resume_input(&mut history, AFTER_INPUT);
            }
            let take = app.update_update_resume(Action::Resume(id));
            let dispatch = app.update_update_resume(reply(take));
            if when == Continued::Dispatch || when == Continued::Never {
                assert!(held(&app, card).is_some());
                assert_eq!(sent(&app, card), None);
                if when == Continued::Dispatch {
                    write_resume_input(&mut history, AFTER_INPUT);
                }
                drop(app.update_update_resume(reply(dispatch)));
            }
        }
        assert!(offered(&app).is_empty());
        if when == Continued::Never {
            assert!(sent(&app, card).is_some_and(|message| message.contains("carry on")));
            assert_eq!(handled(&app), vec![id]);
            continue;
        }
        assert_eq!(sent(&app, card), None);
        assert_eq!(held(&app, card), None);
        assert_eq!(handled(&app), vec![id]);
    }
}

/// Takes `job` in through the window's own poll of the update's status, which
/// follows the one it `knew`.
fn poll(app: &mut Cagents, knew: Option<&str>, job: UpdateJob) {
    drop(
        app.update(Message::UpdateUi(crate::app::update_ui::Action::Polled(
            knew.map(str::to_owned),
            Ok(Some(Box::new(job))),
        ))),
    );
}

#[test]
fn an_offer_outlasts_a_later_update_that_comes_to_nothing() {
    for (phase, continues) in [
        (UpdatePhase::Cancelled, false),
        (UpdatePhase::Failed, false),
        (UpdatePhase::Complete, false),
        // The later update found the first of them at work again, and kept it.
        (UpdatePhase::Complete, true),
    ] {
        let mut app = crate::app::tests::context_inspector_test_app(false);
        let cards = ["one", "two", "three"]
            .map(|name| live_chat_for_provider(&mut app, Provider::Claude, Some(name)));
        let ids = cards.map(|card| session_id(&app, card));
        let stopped = ids
            .iter()
            .map(|id| outcome(*id, Fate::Interrupted, |work| work.turn = true))
            .collect();
        poll(&mut app, None, job(UpdatePhase::Complete, stopped));
        assert_eq!(offered(&app), ids);

        let mut later = job(UpdatePhase::Starting, Vec::new());
        later.id = "update-2".into();
        poll(&mut app, Some("update-1"), later.clone());
        // Resuming would only have the update stop them again.
        drop(app.update(Message::UpdateResume(Action::Resume(ids[0]))));
        drop(app.update(Message::UpdateResume(Action::ResumeAll)));
        assert!(cards.iter().all(|card| sent(&app, *card).is_none()));
        assert!(cards.iter().all(|card| held(&app, *card).is_none()));

        later.phase = phase;
        if continues {
            later
                .in_flight
                .push(outcome(ids[0], Fate::Continued, |work| work.turn = true));
        }
        poll(&mut app, Some("update-2"), later);
        assert_eq!(offered(&app), ids[usize::from(continues)..]);
        drop(app.update(Message::UpdateResume(Action::Resume(ids[2]))));
        assert!(sent(&app, cards[2]).is_some_and(|message| message.contains("carry on")));
    }
}

#[test]
fn a_later_updates_offer_adds_to_the_earlier_one_which_keeps_its_own_record() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let cards = ["one", "two", "three"]
        .map(|name| live_chat_for_provider(&mut app, Provider::Claude, Some(name)));
    let [first, both, second] = cards.map(|card| session_id(&app, card));
    let stopped = |ids: [TerminalId; 2]| {
        ids.map(|id| outcome(id, Fate::Interrupted, |work| work.turn = true))
            .to_vec()
    };
    let earlier = job(UpdatePhase::Complete, stopped([first, both]));
    let mut later = job(UpdatePhase::Complete, stopped([both, second]));
    later.id = "update-2".into();
    offer(&mut app, &earlier, &[]);
    offer(&mut app, &later, &[]);
    assert_eq!(offered(&app), vec![both, second, first]);

    let take = app.update_update_resume(Action::Resume(first));
    drop(app.update_update_resume(reply(take)));
    assert!(sent(&app, cards[0]).is_some_and(|message| message.contains("carry on")));
    assert_eq!(offered(&app), vec![both, second]);
    let store = app.update_resume.store.clone().unwrap();
    assert_eq!(store.handled(&earlier.id).unwrap(), vec![first]);
    assert!(store.handled(&later.id).unwrap().is_empty());
}

/// Resume was pressed just before another update began.
#[test]
fn a_resume_the_record_answers_during_an_update_goes_back_on_offer() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("late"));
    let id = session_id(&app, card);
    let update = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Interrupted, |work| work.turn = true)],
    );
    offer(&mut app, &update, &[]);
    let take = app.update_update_resume(Action::Resume(id));
    let mut later = job(UpdatePhase::Starting, Vec::new());
    later.id = "update-2".into();
    poll(&mut app, None, later.clone());
    drop(app.update_update_resume(reply(take)));
    assert_eq!(sent(&app, card), None);
    assert_eq!(held(&app, card), None);
    later.phase = UpdatePhase::Cancelled;
    poll(&mut app, Some("update-2"), later);
    assert_eq!(offered(&app), vec![id]);
}

#[test]
fn replacing_the_update_discards_a_stale_resume_claim_for_the_same_chat() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some("resumed"));
    let id = session_id(&app, card);
    let old = job(
        UpdatePhase::Complete,
        vec![outcome(id, Fate::Stopped, |work| work.turn = true)],
    );
    offer(&mut app, &old, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    let old_resume = taken_request(&mut app, id).unwrap();

    let mut new = old.clone();
    new.id = "update-2".into();
    offer(&mut app, &new, &[]);
    drop(app.update_update_resume(Action::Resume(id)));
    drop(app.update_update_resume(Action::Taken(
        old.id,
        vec![old_resume],
        Ok(Taken {
            first: vec![id],
            handled: vec![id],
        }),
    )));
    assert_eq!(app.update_resume.taking, vec![id]);
    assert_eq!(sent(&app, card), None);
    assert_eq!(held(&app, card), None);
}

#[test]
fn a_claim_cannot_send_into_a_new_provider_session_on_the_same_terminal_id() {
    let mut app = crate::app::tests::context_inspector_test_app(false);
    let _record = shared(&mut app);
    let card = live_chat_for_provider(&mut app, Provider::Claude, Some(RESUME_SESSION));
    let id = session_id(&app, card);
    let update = job(UpdatePhase::Complete, vec![anchored_outcome(id)]);
    offer(&mut app, &update, &[]);
    drop(app.update_update_resume(Action::HistoryChecked(update.id.clone(), vec![(id, false)])));
    drop(app.update_update_resume(Action::Resume(id)));
    let resume = taken_request(&mut app, id).unwrap();

    let CardKind::Chat(session) = &mut app.card_state_mut(card).unwrap().kind else {
        panic!("the card holds a chat");
    };
    session.launch.session_id = Some(AFTER_INPUT.into());
    assert_eq!(session.id, id);
    drop(app.update_update_resume(Action::Taken(
        update.id,
        vec![resume],
        Ok(Taken {
            first: vec![id],
            handled: vec![id],
        }),
    )));
    assert!(offered(&app).is_empty());
    assert_eq!(sent(&app, card), None);
    assert_eq!(held(&app, card), None);
}
