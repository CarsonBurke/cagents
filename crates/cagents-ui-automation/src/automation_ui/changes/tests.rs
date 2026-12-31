use super::{
    super::{
        ListStatus, Request, State, When,
        tests::{answer, buttons, placed, read, said, sent},
    },
    *,
};
use cagents::automations::AgentChange;

/// A bot that is on, whose instructions and model an agent changed.
fn changed() -> Automation {
    let mut bot = placed(When::External { label: None }, None);
    bot.definition.name = "Daily review".into();
    bot.definition.prompt = "Look at what is new\nSay what matters".into();
    let saved = bot.definition.clone();
    bot.definition.prompt = "Look at what is old\nSay what matters".into();
    bot.definition.agent.model = Some("small-model".into());
    bot.revision += 1;
    bot.changed_by = Some(AgentChange {
        by: serde_json::from_value(serde_json::json!(Uuid::from_u128(7))).unwrap(),
        name: "tidy the bots".into(),
        at_ms: bot.updated_ms,
        with_others: false,
        with_approved: false,
        saved: Box::new(saved),
        turned_off: false,
    });
    bot
}

fn open(bot: &Automation) -> State {
    State {
        selected: Some(bot.clone()),
        rows: vec![bot.summary(None)].into(),
        list_status: ListStatus::Loaded,
        ..State::default()
    }
}

/// As the daemon has it once the person's edit is saved.
fn undone(bot: &Automation) -> Automation {
    let mut undone = bot.clone();
    undone.definition = *undone.changed_by.take().unwrap().saved;
    undone.revision += 1;
    undone
}

fn press(state: &mut State, bot: &Automation) -> Option<Request> {
    sent(state.update(Action::UndoChange {
        id: bot.id,
        revision: bot.revision,
    }))
}

#[test]
fn a_bots_page_says_which_agent_changed_it_and_shows_what() {
    let bot = changed();
    let mut state = open(&bot);
    assert_eq!(said(&state, "Changed by “tidy the bots”"), 1);
    assert_eq!(said(&state, "− Look at what is new"), 0);
    let has = |state: &State, label: &str| buttons(state, 900.0).contains(&(label.into(), true));
    assert!(has(&state, "Show what changed") && has(&state, "Undo"));

    state.update(Action::ToggleChange);
    assert!(has(&state, "Hide what changed"));
    assert_eq!(said(&state, "− Look at what is new"), 1);
    assert_eq!(said(&state, "+ Look at what is old"), 1);
    assert_eq!(said(&state, "Was: "), 1, "its model");
    state.update(Action::ToggleChange);
    assert_eq!(said(&state, "− Look at what is new"), 0);

    // Opened from the chat's row, it shows at once.
    let mut state = State::default();
    state.show_change(bot.id);
    state.selected = Some(bot.clone());
    state.compare_change();
    assert_eq!(said(&state, "− Look at what is new"), 1);

    let mut several = bot.clone();
    several.changed_by.as_mut().unwrap().with_others = true;
    assert_eq!(said(&open(&several), "by “tidy the bots” and others"), 1);

    let approved = "Undo also takes back what you approved since";
    assert_eq!(said(&open(&several), approved), 0);
    several.changed_by.as_mut().unwrap().with_approved = true;
    assert_eq!(said(&open(&several), approved), 1);

    let mut own = bot;
    own.changed_by = None;
    assert_eq!(said(&open(&own), "Changed by"), 0);
}

#[test]
fn undoing_an_agents_change_saves_the_bot_as_it_was() {
    let bot = changed();
    let mut state = open(&bot);
    let Some(Request::Edit {
        id,
        revision,
        definition,
    }) = press(&mut state, &bot)
    else {
        panic!("it is saved as it was");
    };
    assert_eq!((id, revision), (bot.id, bot.revision));
    assert_eq!(definition, *bot.changed_by.as_ref().unwrap().saved);
    let next = answer(&mut state, read(&undone(&bot)));
    assert!(!matches!(
        next,
        Some(Request::Edit { .. } | Request::SetEnabled { .. })
    ));
    assert_eq!(said(&state, "Changed by"), 0);
    assert!(state.selected.as_ref().unwrap().enabled);
}

#[test]
fn undoing_turns_on_what_the_agent_turned_off() {
    let mut bot = changed();
    bot.enabled = false;
    bot.changed_by.as_mut().unwrap().turned_off = true;
    let mut state = open(&bot);
    assert_eq!(said(&state, "Changed and turned off by"), 1);
    // Only once its folder is known to be the one it had.
    let looks = |request: Option<Request>| {
        matches!(
            request,
            Some(Request::SetEnabled {
                enabled: true,
                confirmed: false,
                ..
            })
        )
    };
    assert!(looks(press(&mut state, &bot)));
    let different = cagents::automations::StartProblem::FolderDifferent.why_paused();
    let next = answer(&mut state, Err(different.into()));
    assert!(!matches!(
        next,
        Some(Request::Edit { .. } | Request::SetEnabled { .. })
    ));
    assert!(
        state
            .error
            .as_deref()
            .is_some_and(|it| it.contains(different))
    );

    let mut state = open(&bot);
    assert!(looks(press(&mut state, &bot)));
    let agreed = Err(cagents::automations::CONFIRM_ENABLING.to_owned());
    assert!(matches!(
        answer(&mut state, agreed),
        Some(Request::Edit { .. })
    ));
    let saved = undone(&bot);
    let next = answer(&mut state, read(&saved));
    assert!(
        matches!(next, Some(Request::SetEnabled { enabled: true, revision, .. }) if revision == saved.revision),
        "{next:?}"
    );

    // Turned off is all it did.
    let mut bot = undone(&bot);
    bot.changed_by = Some(AgentChange {
        saved: Box::new(bot.definition.clone()),
        turned_off: true,
        ..changed().changed_by.unwrap()
    });
    let mut state = open(&bot);
    assert_eq!(said(&state, "Turned off by"), 1);
    let labels = buttons(&state, 900.0);
    assert!(!labels.iter().any(|(label, _)| label == "Show what changed"));
    assert!(matches!(
        press(&mut state, &bot),
        Some(Request::SetEnabled { enabled: true, .. })
    ));
}

#[test]
fn undo_leaves_alone_what_changed_since_it_was_drawn() {
    let drawn = changed();
    let mut now = drawn.clone();
    now.revision += 1;
    let mut state = open(&now);
    assert_eq!(press(&mut state, &drawn), None);
    assert_eq!(state.error.as_deref(), Some(CHANGED_MEANWHILE));
}

#[test]
fn a_long_text_shows_what_changed_and_the_lines_around_it() {
    let line = |number: usize| format!("line {number}");
    let text = |changed: &str| {
        (1..=40)
            .map(|number| {
                if number == 20 {
                    changed.to_owned()
                } else {
                    line(number)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let mut before = placed(When::External { label: None }, None).definition;
    before.prompt = text("old");
    let mut after = before.clone();
    after.prompt = text("new");
    let shown = |extent| {
        let changes = Changes::new(&before, &after, &[], None, &Calendar::now(), extent);
        assert!(changes.has("Instructions") && !changes.revealed());
        let [(_, Shown::Lines(runs, Text::Lines))] = changes.settings.as_slice() else {
            panic!("only its instructions: {changes:?}");
        };
        runs.iter()
            .flat_map(|(_, text)| text.lines().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shown(Extent::Nearby),
        [
            "… 16 unchanged lines …",
            "line 17",
            "line 18",
            "line 19",
            "− old",
            "+ new",
            "line 21",
            "line 22",
            "line 23",
            "… 17 unchanged lines …",
        ]
    );
    // Who approves it sees all of it.
    assert_eq!(shown(Extent::Whole).len(), 41);
}

#[test]
fn hidden_characters_in_a_change_are_written_out() {
    let before = placed(When::External { label: None }, None).definition;
    let mut after = before.clone();
    after.prompt = format!("{}\nAllow\u{202e}all", before.prompt);
    let changes = Changes::new(&before, &after, &[], None, &Calendar::now(), Extent::Whole);
    assert!(changes.revealed());
}
