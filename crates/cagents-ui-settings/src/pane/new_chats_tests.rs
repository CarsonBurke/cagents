//! What the New chats settings say and offer, as assistive technology and
//! the eye read them.

use cagents::{agent::Provider, new_agents::Unavailable, settings::StartWith};
use cagents_ui_kit::{
    settings_widgets::Group,
    ui_controls::{self, Choice},
};
use cosmic::{
    Element,
    iced::{
        self, Rectangle,
        advanced::{
            Layout, layout, mouse,
            widget::{Id, Operation, Tree},
        },
    },
};

use super::{
    Action,
    new_chats::{self, NewChats, NewChatsAgent, NewChatsChoice, NewChatsScope},
};

fn choice(values: &[(Option<&str>, &str)], selected: Option<usize>) -> NewChatsChoice {
    NewChatsChoice {
        values: values
            .iter()
            .map(|(value, label)| (value.map(str::to_owned), (*label).to_owned()))
            .collect(),
        selected,
    }
}

fn claude() -> NewChatsAgent {
    NewChatsAgent {
        provider: Provider::Claude,
        start: Choice::Chosen,
        problem: None,
        model: choice(
            &[(None, "Opus 5.6 (default)"), (Some("sonnet"), "Sonnet 5")],
            Some(1),
        ),
        effort: choice(
            &[(None, "Medium (default)"), (Some("high"), "High")],
            Some(1),
        ),
        permission_mode: choice(
            &[
                (None, "Claude Code’s own permissions"),
                (Some("acceptEdits"), "Auto-accept edits"),
            ],
            Some(1),
        ),
        warnings: Vec::new(),
    }
}

fn chats(start_with: StartWith) -> NewChats {
    NewChats {
        start_with,
        agents: vec![claude()],
        scope: NewChatsScope::Computer,
    }
}

/// Every text drawn, and the name and description of every control.
#[derive(Default)]
pub(super) struct Read {
    texts: Vec<String>,
    names: Vec<String>,
}

impl Operation for Read {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
        operate(self);
    }

    fn text(&mut self, _id: Option<&Id>, _bounds: Rectangle, text: &str) {
        self.texts.push(text.to_owned());
    }
}

fn read(chats: &NewChats, query: &str, width: f32) -> Option<Read> {
    read_group(new_chats::group(chats), query, width)
}

pub(super) fn read_group(group: Group<'_, Action>, query: &str, width: f32) -> Option<Read> {
    let mut element: Element<'_, Action> = group.view("Chats", query)?;
    let renderer = ui_controls::accessibility_probe::headless_renderer();
    let mut tree = Tree::new(element.as_widget());
    let node = element.as_widget_mut().layout(
        &mut tree,
        &renderer,
        &layout::Limits::new(iced::Size::ZERO, iced::Size::new(width, 4000.0)),
    );
    let mut read = Read::default();
    element
        .as_widget_mut()
        .operate(&mut tree, Layout::new(&node), &renderer, &mut read);
    let nodes =
        element
            .as_widget()
            .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
    read.names = nodes
        .root()
        .iter()
        .chain(nodes.children())
        .filter_map(|node| node.node().label().map(ToOwned::to_owned))
        .collect();
    Some(read)
}

pub(super) fn says(read: &Read, text: &str) -> bool {
    read.texts
        .iter()
        .chain(&read.names)
        .any(|said| said.contains(text))
}

#[test]
fn what_was_used_last_is_shown_and_only_chosen_below_when_it_stays_put() {
    for width in [320.0, 900.0] {
        let last = read(&chats(StartWith::LastUsed), "", width).unwrap();
        assert!(says(&last, "Sonnet 5 · High · Auto-accept edits"));
        assert!(says(&last, "Used last"));
        assert!(
            !says(&last, "Start new chats on Claude Code"),
            "nothing to choose while chats choose it: {:?}",
            last.names
        );
        let fixed = read(&chats(StartWith::Fixed), "", width).unwrap();
        assert!(says(&fixed, "Start new chats on Claude Code"));
        assert!(!says(&fixed, "Used last"));
    }
}

#[test]
fn a_problem_comes_with_what_fixes_it_and_a_replacement_is_said() {
    let mut chats = chats(StartWith::Fixed);
    chats.agents[0].problem = Some((
        Unavailable::SignedOut,
        "Claude Code is signed out. New chats start on Codex until you sign in.".into(),
    ));
    chats.agents[0].warnings = vec!["Claude Code no longer offers Opus 4.8.".into()];
    let shown = read(&chats, "", 900.0).unwrap();
    assert!(says(&shown, "until you sign in"));
    assert!(says(&shown, "Open Accounts"));
    assert!(says(&shown, "no longer offers Opus 4.8"));
    chats.agents[0].problem = Some((Unavailable::TurnedOff, "Claude Code is turned off.".into()));
    assert!(says(
        &read(&chats, "", 900.0).unwrap(),
        "Turn on Claude Code"
    ));
}

#[test]
fn a_devices_own_defaults_are_read_here_and_changed_there() {
    let mut chats = chats(StartWith::Fixed);
    chats.scope = NewChatsScope::Device("amd".into());
    let shown = read(&chats, "", 900.0).unwrap();
    assert!(says(&shown, "Change them in cagents on amd."));
    assert!(says(&shown, "Sonnet 5 · High · Auto-accept edits"));
    assert!(!says(&shown, "Start new chats on Claude Code"));
    assert!(!says(&shown, "What you used last"));
}

#[test]
fn the_settings_are_found_by_what_they_choose_and_by_their_keys() {
    let chats = chats(StartWith::Fixed);
    for query in [
        "default model",
        "permission",
        "effort",
        "new_agents",
        "claude code",
    ] {
        assert!(read(&chats, query, 900.0).is_some(), "{query}");
    }
    assert!(read(&chats, "terminal theme", 900.0).is_none());
}
