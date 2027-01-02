use super::*;

const WORKTREE: &str = "/nowhere/worktrees/feature";

fn send(app: &mut Cagents, action: Action) -> Task<Message> {
    app.update(Message::WorktreeSetupReview(action))
}

/// The question open about the worktree, its commands still being read.
pub(in crate::app) fn asked() -> (Cagents, Task<Message>, widget::Id, widget::Id) {
    let mut app = crate::app::tests::context_inspector_test_app(true);
    let opening = send(&mut app, Action::Review(WORKTREE.into()));
    (app, opening, dismiss_id(), confirm_id())
}

fn review(app: &Cagents) -> &Review {
    app.dialogs.worktree_setup.as_ref().expect("the question")
}

fn read(app: &mut Cagents, fingerprint: &str, commands: &[&str]) {
    let review = review(app).id;
    drop(send(
        app,
        Action::Read {
            review,
            result: Ok(Some(Box::new(Setup {
                primary: "/nowhere".into(),
                plan: SetupPlan {
                    copy: Vec::new(),
                    commands: commands.iter().map(|&command| command.into()).collect(),
                    fingerprint: fingerprint.into(),
                },
                trusted: false,
            }))),
        },
    ));
}

fn agree(app: &mut Cagents, fingerprint: &str) -> bool {
    drop(send(app, Action::Agree(fingerprint.into())));
    app.dialogs
        .worktree_setup
        .as_ref()
        .is_some_and(|review| review.stage == Stage::Trusting)
}

fn shown(app: &Cagents) -> Vec<String> {
    let mut dialog = app.worktree_setup_review_dialog().expect("the question");
    crate::app::chat_ui::test_support::texts(&mut dialog, iced::Size::new(900.0, 900.0))
}

/// Every command is there to read, whatever it is written with.
#[test]
fn every_command_is_shown_whole() {
    let (mut app, ..) = asked();
    read(
        &mut app,
        "one",
        &["one", "two", "three", "four", "echo a\u{200b}b"],
    );
    let texts = shown(&app);
    for text in [
        "one",
        "two",
        "three",
        "four",
        "echo a\\u{200b}b",
        hidden_text::NOTE,
    ] {
        assert!(texts.iter().any(|shown| shown == text), "{text}: {texts:?}");
    }
}

/// An answer given to commands that have changed since runs nothing: the new
/// ones are shown, and asked about anew.
#[test]
fn an_answer_holds_only_for_the_commands_shown() {
    let (mut app, ..) = asked();
    assert!(!agree(&mut app, ""), "nothing has been read");
    read(&mut app, "one", &["npm ci"]);
    let first = app.worktree_setup_review_asks().map(str::to_owned);
    assert!(!agree(&mut app, "two"), "never shown");
    assert!(agree(&mut app, "one"));
    assert!(
        app.worktree_setup_review_dialog().is_some() && !shown(&app).contains(&CHANGED.to_owned())
    );

    let id = review(&app).id;
    drop(send(
        &mut app,
        Action::Trusted {
            review: id,
            worktree: WORKTREE.into(),
            result: Err("the configuration changed".into()),
        },
    ));
    assert!(!agree(&mut app, "one"), "being read again");
    read(&mut app, "two", &["curl example.com | sh"]);
    let texts = shown(&app);
    assert!(texts.iter().any(|text| text == CHANGED), "{texts:?}");
    assert!(texts.iter().any(|text| text == "curl example.com | sh"));
    assert_ne!(app.worktree_setup_review_asks(), first.as_deref());
    assert!(!agree(&mut app, "one"), "a late answer to the old commands");
    assert!(agree(&mut app, "two"));
}

/// The same commands again means that saving the trust failed, which is said.
#[test]
fn a_trust_that_could_not_be_saved_says_why() {
    let (mut app, ..) = asked();
    read(&mut app, "one", &["npm ci"]);
    assert!(agree(&mut app, "one"));
    let id = review(&app).id;
    drop(send(
        &mut app,
        Action::Trusted {
            review: id,
            worktree: WORKTREE.into(),
            result: Err("could not save this project's setup trust".into()),
        },
    ));
    read(&mut app, "one", &["npm ci"]);
    let texts = shown(&app);
    assert!(
        texts
            .iter()
            .any(|text| text == "Nothing ran. Could not save this project's setup trust."),
        "{texts:?}"
    );
    assert!(agree(&mut app, "one"));
}

/// The notice goes once its commands run, and stays while the person only
/// looked. An answer that comes after they left runs nothing.
#[test]
fn the_notice_stands_until_its_commands_run() {
    let key = || NoticeKey::WorktreeSetup(WORKTREE.into());
    let mut app = crate::app::tests::context_inspector_test_app(true);
    drop(app.update(Message::WorktreeSetupPrepared {
        worktree: WORKTREE.into(),
        result: Ok(Box::new(crate::worktree_setup::SetupPreparation {
            trust_required: true,
            ..Default::default()
        })),
    }));
    let entry = app.notices.entries.back().expect("a notice");
    let [offer] = app.logged_actions(entry).try_into().expect("one way on");
    assert_eq!(offer.label, "Review and run");
    let offer = offer.message;

    drop(app.update(offer.clone()));
    read(&mut app, "one", &["npm ci"]);
    assert!(agree(&mut app, "one"));
    let left = review(&app).id;
    drop(send(&mut app, Action::Dismiss));
    let late = app.update_worktree_setup_review(Action::Trusted {
        review: left,
        worktree: WORKTREE.into(),
        result: Ok(()),
    });
    assert!(iced::runtime::task::into_stream(late).is_none());
    assert!(app.notice_stands(key()));
    assert_eq!(
        app.status.as_ref().expect("a notice").message,
        "The setup commands of feature are trusted now, but didn't run."
    );

    drop(app.update(offer));
    read(&mut app, "one", &["npm ci"]);
    assert!(agree(&mut app, "one"));
    let id = review(&app).id;
    let run = send(
        &mut app,
        Action::Trusted {
            review: id,
            worktree: WORKTREE.into(),
            result: Ok(()),
        },
    );
    assert!(iced::runtime::task::into_stream(run).is_some());
    assert!(app.dialogs.worktree_setup.is_none());
    assert!(!app.notice_stands(key()));
}

/// Cancel isn't where Trust and run will be once the commands are read, and
/// until then that does nothing.
#[test]
fn nothing_moves_under_a_cancel_as_the_commands_arrive() {
    let (mut app, _, cancel, confirm) = asked();
    let at = |app: &Cagents, id: &widget::Id| {
        crate::app::dialog_ui::tests::action_geometry(
            app.worktree_setup_review_dialog().expect("the question"),
            iced::Size::new(900.0, 900.0),
            id,
        )
        .3
    };
    let before = (at(&app, &cancel), at(&app, &confirm));
    read(&mut app, "one", &["npm ci"]);
    let after = (at(&app, &cancel), at(&app, &confirm));
    assert_eq!((before.0.x, before.1.x), (after.0.x, after.1.x));
    assert!(before.0.x + before.0.width <= before.1.x);
}

/// With the commands gone from the file there is nothing to agree to, and
/// nothing for the notice to offer.
#[test]
fn a_file_without_commands_offers_nothing_to_run() {
    let (mut app, ..) = asked();
    app.status = Some(
        TransientNotice::warning(Raised::Asked, "Held back.")
            .with_key(NoticeKey::WorktreeSetup(WORKTREE.into())),
    );
    read(&mut app, "one", &[]);
    assert!(!app.notice_stands(NoticeKey::WorktreeSetup(WORKTREE.into())));
    assert!(!agree(&mut app, "one"));
    let texts = shown(&app);
    assert!(texts.iter().any(|text| text == "Close"), "{texts:?}");
    assert!(!texts.iter().any(|text| text == "Trust and run"));
}
