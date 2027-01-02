//! What the window says of the steward queue wherever its branches and pull
//! requests already are: the state of one that is in it, and what the person
//! can do about it there. The Candidates list, a candidate's page and a pull
//! request's review say and offer the same.

use std::{borrow::Cow, collections::HashMap, path::Path, sync::Arc};

use cosmic::{Element, Theme, iced, widget};
use uuid::Uuid;

pub use crate::candidates::steward::{Landing, landing, line, words};
use crate::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Mode, Queue, Request, State, left_work, notes, was_to_merge},
    },
    design,
    github_identity::PullRequestKey,
    interaction::{RichTip, tooltip},
    model::AgentId,
    ui_controls::{Icon, owned, pointer_moves_focus, popover_item, popover_item_unavailable},
    work::ItemKey,
};

pub const MENU_WIDTH: f32 = 280.0;

/// What the person asked for, which the application carries out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Change the queue.
    Ask(Request),
    /// Open the chat of the agent that works or worked on an item.
    OpenAgent(AgentId),
    /// Stop the run that has an item.
    StopRun { automation: Uuid, firing: Uuid },
    /// Go to the built-in PR merger, to turn it on or have it take more.
    OpenPrMerger,
}

/// Something to do with one item, as a menu offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub label: &'static str,
    pub detail: &'static str,
    pub icon: Icon,
    /// `None` for one that says why there is nothing to do yet.
    pub command: Option<Command>,
    /// Whether it begins another group than the one before.
    pub divided: bool,
}

pub fn mode_icon(mode: Mode) -> Icon {
    match mode {
        Mode::Soft => Icon::Agent,
        Mode::Merge => Icon::MergedPullRequest,
    }
}

/// What marking with `mode` comes to. The automation's own prompt says what
/// is done; the queue only tells it the mode.
pub fn mode_detail(mode: Mode) -> &'static str {
    match mode {
        Mode::Soft => "Queue it, leaving the merge to you",
        Mode::Merge => "Queue it, to be merged as well",
    }
}

/// Where no bot that is on takes the work.
fn set_up() -> Choice {
    Choice {
        label: "Set up PR merger",
        detail: "Have it take this work",
        icon: Icon::MergedPullRequest,
        command: Some(Command::OpenPrMerger),
        divided: false,
    }
}

/// What can be done with `item` as the queue has it.
pub fn choices(queue: &Queue, item: &ItemRef) -> Vec<Choice> {
    choices_if(queue, item, queue.taken.includes(&item.project))
}

/// As [`choices`], for an item that may not name its project. `taken` is
/// whether a bot takes the work of that.
pub fn choices_if(queue: &Queue, item: &ItemRef, taken: bool) -> Vec<Choice> {
    let mark = |mode: Mode| Choice {
        label: mode.label(),
        detail: mode_detail(mode),
        icon: mode_icon(mode),
        command: Some(Command::Ask(Request::Mark {
            items: vec![item.clone()],
            mode,
        })),
        divided: false,
    };
    // Nothing would come of marking work that no bot takes.
    let marks = || {
        if taken {
            vec![mark(Mode::Soft), mark(Mode::Merge)]
        } else {
            vec![set_up()]
        }
    };
    let Some(entry) = queue.of(item) else {
        return marks();
    };
    let chat = entry.agent.map(|agent| Choice {
        label: "Open its chat",
        detail: "Go to the agent that works on it",
        icon: Icon::Chat,
        command: Some(Command::OpenAgent(agent)),
        divided: false,
    });
    if entry.is_held() {
        let chat = chat.unwrap_or(Choice {
            label: "Open its chat",
            detail: "Its agent hasn’t started yet",
            icon: Icon::Chat,
            command: None,
            divided: false,
        });
        let stop = entry
            .automation
            .as_ref()
            .zip(entry.firing)
            .map(|(automation, firing)| Choice {
                label: "Stop its run",
                detail: "What it has done so far stays",
                icon: Icon::Stop,
                command: Some(Command::StopRun {
                    automation: automation.id,
                    firing,
                }),
                divided: true,
            });
        return std::iter::once(chat).chain(stop).collect();
    }
    let remove = Choice {
        label: "Take off the queue",
        detail: "Its branch and pull request stay as they are",
        icon: Icon::Close,
        command: Some(Command::Ask(Request::Remove {
            ids: vec![entry.id],
        })),
        divided: true,
    };
    if entry.state != State::Queued {
        // Finished: marking it queues it again.
        return chat
            .map(|chat| Choice {
                detail: "Go to the agent that worked on it",
                ..chat
            })
            .into_iter()
            .chain(marks())
            .chain([remove])
            .collect();
    }
    let mut waiting = queue
        .entries
        .iter()
        .filter(|entry| entry.state == State::Queued)
        .map(|entry| entry.id);
    let first = waiting.next();
    let last = waiting.next_back().or(first);
    let to = |before| {
        Some(Command::Ask(Request::Move {
            id: entry.id,
            before,
        }))
    };
    let mut choices = Vec::with_capacity(5);
    if entry.automation.is_none() {
        choices.push(set_up());
    }
    let before_moves = choices.len();
    if first != Some(entry.id) {
        choices.push(Choice {
            label: "Take next",
            detail: "Ahead of everything else that waits",
            icon: Icon::ChevronUp,
            command: to(first),
            divided: before_moves > 0,
        });
    }
    if last != Some(entry.id) {
        choices.push(Choice {
            label: "Move to the end",
            detail: "After everything else that waits",
            icon: Icon::ChevronDown,
            command: to(None),
            divided: before_moves > 0 && choices.len() == before_moves,
        });
    }
    // It keeps its place and takes the other mode.
    choices.push(Choice {
        detail: match entry.mode {
            Mode::Soft => "Keep its place, to be merged as well",
            Mode::Merge => "Keep its place, leaving the merge to you",
        },
        divided: !choices.is_empty(),
        ..mark(match entry.mode {
            Mode::Soft => Mode::Merge,
            Mode::Merge => Mode::Soft,
        })
    });
    choices.push(remove);
    choices
}

/// What can be done with `items` together, as each may be anywhere in the
/// queue: mark those that a bot takes, and take off those that no run has.
pub fn choices_for_all(queue: &Queue, items: &[ItemRef]) -> Vec<Choice> {
    let taken: Vec<_> = items
        .iter()
        .filter(|item| queue.taken.includes(&item.project))
        .cloned()
        .collect();
    let mut choices: Vec<_> = if taken.is_empty() {
        vec![set_up()]
    } else {
        [
            (Mode::Soft, "Steward selected"),
            (Mode::Merge, "Steward and merge selected"),
        ]
        .map(|(mode, label)| Choice {
            label,
            detail: mode_detail(mode),
            icon: mode_icon(mode),
            command: Some(Command::Ask(Request::Mark {
                items: taken.clone(),
                mode,
            })),
            divided: false,
        })
        .into()
    };
    let entries = Lookup::new(queue);
    let mut ids: Vec<_> = items
        .iter()
        .filter_map(|item| queue.entries.get(entries.find(item)?))
        .filter(|entry| !entry.is_held())
        .map(|entry| entry.id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    if !ids.is_empty() {
        choices.push(Choice {
            label: "Take selected off the queue",
            detail: "Except those an agent works on",
            icon: Icon::Close,
            command: Some(Command::Ask(Request::Remove { ids })),
            divided: true,
        });
    }
    choices
}

/// What one key does with `items` together: mark those that aren't on the queue
/// yet or came off it finished, or once all of them wait there, take them off.
/// Where no bot would take what isn't there yet, it goes to the one to set up.
/// Nothing where an agent has them all.
pub fn toggle(queue: &Queue, items: &[ItemRef]) -> Option<Command> {
    toggle_if(queue, items, |item| queue.taken.includes(&item.project))
}

/// As [`toggle`], for items that may not name their project. `taken` is whether
/// a bot takes the work of an item's.
pub fn toggle_if(
    queue: &Queue,
    items: &[ItemRef],
    taken: impl Fn(&ItemRef) -> bool,
) -> Option<Command> {
    let mut waiting = Vec::new();
    let mut unmarked = Vec::new();
    let mut untaken = false;
    for item in items {
        match queue.of(item) {
            Some(entry) if entry.is_held() => {}
            Some(entry) if entry.state == State::Queued => waiting.push(entry.id),
            Some(_) | None if taken(item) => unmarked.push(item.clone()),
            Some(_) | None => untaken = true,
        }
    }
    if !unmarked.is_empty() {
        // One that is taken up again goes as far as it was to go before.
        let mode = match &unmarked[..] {
            [item] => queue.of(item).map_or(Mode::Soft, |entry| entry.mode),
            _ => Mode::Soft,
        };
        Some(Command::Ask(Request::Mark {
            items: unmarked,
            mode,
        }))
    } else if !waiting.is_empty() {
        Some(Command::Ask(Request::Remove { ids: waiting }))
    } else {
        untaken.then_some(Command::OpenPrMerger)
    }
}

/// What a control that does [`toggle`]'s `command` for one item says, and its
/// tip. `again` says whether the item is on the queue in some way already.
pub fn toggle_words(command: &Command, again: bool) -> (&'static str, &'static str) {
    match command {
        Command::Ask(Request::Remove { .. }) => ("Don’t steward", "Take it off the queue"),
        Command::Ask(Request::Mark { mode, .. }) => (
            if again { "Steward again" } else { mode.label() },
            mode_detail(*mode),
        ),
        Command::OpenPrMerger => (set_up().label, set_up().detail),
        _ => (Mode::Soft.label(), mode_detail(Mode::Soft)),
    }
}

/// What the state doesn't say by itself: how far it is to be taken, by which
/// automation, and why it is in that state.
pub fn tip(entry: &Entry, landing: Option<Landing>) -> RichTip<'static> {
    notes(entry, landing)
        .into_iter()
        .fold(RichTip::new(entry.mode.label()), RichTip::note)
}

/// How an entry's state is drawn as text.
pub fn text_class(
    entry: &Entry,
    landing: Option<Landing>,
) -> fn(&Theme) -> iced::widget::text::Style {
    match entry.state {
        // Green only once it is what was asked for.
        State::Done if was_to_merge(entry) && landing != Some(Landing::Merged) => {
            design::muted_text
        }
        State::Done if !was_to_merge(entry) && left_work(entry) => design::muted_text,
        State::Queued => design::muted_text,
        State::Running => design::accent_text,
        State::NeedsMe => design::warning_text,
        State::Done => design::success_text,
        State::Failed => design::destructive_text,
    }
}

/// `text`, which says an entry's state, in that state's colour and with the
/// rest of what there is to say on hover.
pub fn state_text<'a, Message: 'a>(
    text: impl Into<Cow<'a, str>> + 'a,
    entry: &Entry,
    landing: Option<Landing>,
) -> Element<'a, Message> {
    tooltip(
        design::caption(text)
            .class(cosmic::theme::Text::Custom(text_class(entry, landing)))
            .wrapping(iced::widget::text::Wrapping::None),
        tip(entry, landing),
    )
}

/// The choices as a popover of their own.
pub fn popover_choices<'a, Message: Clone + 'static>(
    choices: Vec<Choice>,
    message: impl Fn(Command) -> Message,
) -> Element<'a, Message> {
    pointer_moves_focus(crate::interaction::keyboard_list(
        widget::column::with_children(popover_rows(choices, message)).width(MENU_WIDTH),
        true,
    ))
}

/// The choices as rows of a popover that may hold others, in one keyboard
/// list with them.
pub fn popover_rows<'a, Message: Clone + 'static>(
    choices: Vec<Choice>,
    message: impl Fn(Command) -> Message,
) -> Vec<Element<'a, Message>> {
    let mut items = Vec::with_capacity(choices.len() + 1);
    for choice in choices {
        if choice.divided {
            items.push(design::horizontal_rule());
        }
        items.push(match choice.command {
            Some(command) => owned(
                choice.label,
                crate::interaction::keyboard_list_row(popover_item(
                    choice.icon.handle(),
                    choice.label,
                    choice.detail,
                    message(command),
                )),
            ),
            None => owned(
                choice.label,
                crate::interaction::keyboard_list_row(popover_item_unavailable(
                    choice.icon.handle(),
                    choice.label,
                    choice.detail,
                )),
            ),
        });
    }
    items
}

/// A choice as the native menu takes one. Choices are told apart by where
/// they are, not by what they do.
struct Picked<'a, Message>(&'a Choice, fn(Command) -> Message);

impl<Message> Clone for Picked<'_, Message> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Message> Copy for Picked<'_, Message> {}

impl<Message> PartialEq for Picked<'_, Message> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl<Message> Eq for Picked<'_, Message> {}

impl<Message> widget::menu::Action for Picked<'_, Message> {
    type Message = Message;

    fn message(&self) -> Message {
        // A disabled entry sends nothing, whatever it is given here.
        let command = self.0.command.clone();
        self.1(command.unwrap_or(Command::Ask(Request::Read)))
    }
}

/// The choices as a context menu shows them.
pub fn menu_choices<Message: Clone + 'static>(
    choices: &[Choice],
    message: fn(Command) -> Message,
) -> Vec<widget::menu::Tree<Message>> {
    use widget::menu::Item;
    let mut entries = Vec::with_capacity(choices.len() + 2);
    for choice in choices {
        if choice.divided {
            entries.push(Item::Divider);
        }
        let label = choice.label;
        let icon = Some(choice.icon.handle());
        let picked = Picked(choice, message);
        entries.push(if choice.command.is_some() {
            Item::Button(label, icon, picked)
        } else {
            Item::ButtonDisabled(label, icon, picked)
        });
    }
    widget::menu::items(&HashMap::new(), entries)
}

/// Finds many items' entries at once: a list has hundreds of rows, and
/// comparing addresses pair by pair would read each of them every time.
pub struct Lookup<'a> {
    queue: &'a Queue,
    by_address: HashMap<String, usize>,
    by_key: HashMap<(&'a Path, &'a ItemKey), Vec<usize>>,
}

/// The same text for every spelling of one pull request's address.
fn address(url: &str) -> String {
    PullRequestKey::from_url(url).map_or_else(|_| url.to_owned(), |key| key.canonical())
}

impl<'a> Lookup<'a> {
    pub fn new(queue: &'a Queue) -> Self {
        let mut by_address = HashMap::new();
        let mut by_key: HashMap<_, Vec<usize>> = HashMap::new();
        for (at, entry) in queue.entries.iter().enumerate() {
            if let Some(url) = &entry.item.pull_request {
                by_address.entry(address(url)).or_insert(at);
            }
            by_key
                .entry((entry.item.project.as_path(), &entry.item.key))
                .or_default()
                .push(at);
        }
        Self {
            queue,
            by_address,
            by_key,
        }
    }

    /// Where the entry [`Queue::of`] finds for `item` is.
    pub fn find(&self, item: &ItemRef) -> Option<usize> {
        let named = item
            .pull_request
            .as_deref()
            .and_then(|url| self.by_address.get(&address(url)).copied());
        let keyed = self
            .by_key
            .get(&(item.project.as_path(), &item.key))
            .and_then(|places| {
                places
                    .iter()
                    .copied()
                    .find(|at| self.queue.entries[*at].is(item))
            });
        named.into_iter().chain(keyed).min()
    }
}

/// A queue shared by the views that show it.
pub type Shared = Option<Arc<Queue>>;

/// Fixtures the views' tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;
    use crate::candidates::steward::Taker;
    use uuid::Uuid;

    pub fn branch(name: &str) -> ItemRef {
        ItemRef {
            project: "/atlas/.git".into(),
            key: ItemKey::Branch(name.into()),
            pull_request: None,
        }
    }

    /// An entry of `item` in `state`, as an automation called Nightly has it.
    pub fn entry(item: ItemRef, state: State) -> Entry {
        let runs = state != State::Queued;
        let ended = matches!(state, State::Done | State::Failed);
        Entry {
            id: Uuid::new_v4(),
            item,
            mode: Mode::Soft,
            state,
            queued_at_unix_ms: 1,
            queued_by: None,
            finished_at_unix_ms: ended.then_some(2),
            automation: Some(Taker {
                id: Uuid::nil(),
                name: "Nightly".into(),
            }),
            firing: runs.then(Uuid::new_v4),
            agent: runs.then(AgentId::new),
            note: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        test_support::{branch, entry},
        *,
    };
    use crate::candidates::steward::Taken;

    fn labels(queue: &Queue, item: &ItemRef) -> Vec<&'static str> {
        choices(queue, item)
            .iter()
            .map(|choice| choice.label)
            .collect()
    }

    #[test]
    fn an_entry_says_its_state_and_its_place_among_those_that_wait() {
        let queue = Queue {
            entries: vec![
                entry(branch("runs"), State::Running),
                entry(branch("one"), State::Queued),
                entry(branch("two"), State::Queued),
                entry(branch("asks"), State::NeedsMe),
                entry(branch("done"), State::Done),
            ],
            ..Default::default()
        };
        let said: Vec<_> = queue
            .entries
            .iter()
            .map(|entry| words(&queue, entry, None))
            .collect();
        assert_eq!(
            said,
            ["Running", "Queued 1", "Queued 2", "Needs you", "Finished"]
        );
        assert_eq!(line(&queue, &queue.entries[2], None), "Steward: Queued 2");
    }

    #[test]
    fn one_that_waits_says_when_more_than_its_turn_is_missing() {
        let mut queue = Queue {
            entries: vec![entry(branch("one"), State::Queued)],
            ..Default::default()
        };
        queue.entries[0].note = Some("Its project is closed".into());
        assert_eq!(words(&queue, &queue.entries[0], None), "Queued 1 · held up");
        let mut limited = entry(branch("two"), State::Running);
        limited.note = Some("Waits for its account’s usage limit".into());
        assert_eq!(words(&queue, &limited, None), "Running · held up");
        assert_eq!(
            tip(&limited, None).plain(),
            "Steward\n“Nightly” has taken it and can’t go on yet\nWaits for its account’s usage limit"
        );
        assert_eq!(
            tip(&queue.entries[0], None).plain(),
            "Steward\n“Nightly” takes it once it can\nIts project is closed"
        );
        queue.entries[0].automation = None;
        assert_eq!(
            words(&queue, &queue.entries[0], None),
            "Queued 1 · no automation on"
        );
    }

    #[test]
    fn one_to_be_merged_says_whether_it_was() {
        let mut done = entry(branch("one"), State::Done);
        let queue = Queue::default();
        assert_eq!(words(&queue, &done, Some(Landing::NotMerged)), "Finished");
        done.mode = Mode::Merge;
        assert_eq!(words(&queue, &done, None), "Finished");
        assert_eq!(words(&queue, &done, Some(Landing::Merged)), "Merged");
        assert_eq!(
            words(&queue, &done, Some(Landing::NotMerged)),
            "Finished · not merged"
        );
        assert_eq!(
            tip(&done, Some(Landing::NotMerged)).plain(),
            "Steward and merge\n“Nightly” worked on it, and its pull request hasn’t merged. Its chat says how far it came"
        );
        let none = Some(Landing::NoneFound);
        assert_eq!(
            words(&queue, &done, none),
            "Finished · no pull request found"
        );
        assert_eq!(
            tip(&done, none).plain(),
            "Steward and merge\n“Nightly” worked on it, and cagents found no pull request from its branch. One opened by another account can take half an hour to show. Its chat says how far it came"
        );
        done.mode = Mode::Soft;
        assert_eq!(words(&queue, &done, none), "Finished", "none was asked for");
        done.mode = Mode::Merge;
        done.state = State::Failed;
        assert_eq!(words(&queue, &done, Some(Landing::NotMerged)), "Failed");
    }

    #[test]
    fn one_whose_background_work_was_stopped_says_so_beside_what_its_agent_said() {
        let stopped = format!("{}gh pr checks", crate::automations::STOPPED_WITH_IT);
        let said = "When its run ended, its agent said: “Waiting for the checks.”";
        let mut done = entry(branch("one"), State::Done);
        let queue = Queue::default();
        done.note = Some(said.into());
        assert_eq!(words(&queue, &done, None), "Finished");
        done.note = Some(format!("{stopped}. {said}"));
        let left = "Finished · background work stopped";
        assert_eq!(words(&queue, &done, None), left);
        assert_eq!(
            tip(&done, None).plain(),
            format!("Steward\n“Nightly” worked on it\n{stopped}. {said}")
        );
        done.mode = Mode::Merge;
        assert_eq!(words(&queue, &done, None), left);
        assert_eq!(words(&queue, &done, Some(Landing::Merged)), "Merged");
    }

    #[test]
    fn work_that_no_bot_takes_is_offered_the_pr_merger_instead() {
        let set_up = |choice: &Choice| choice.command == Some(Command::OpenPrMerger);
        let mut queue = Queue {
            entries: vec![
                entry(branch("one"), State::Queued),
                entry(branch("done"), State::Done),
            ],
            taken: Taken::NOTHING,
        };
        assert_eq!(labels(&queue, &branch("new")), ["Set up PR merger"]);
        assert_eq!(
            labels(&queue, &branch("done")),
            ["Open its chat", "Set up PR merger", "Take off the queue"]
        );
        let key = toggle(&queue, &[branch("new")]).unwrap();
        assert_eq!(key, Command::OpenPrMerger);
        assert_eq!(toggle_words(&key, false).0, "Set up PR merger");
        assert_eq!(
            toggle(&queue, &[branch("new"), branch("one")]),
            Some(Command::Ask(Request::Remove {
                ids: vec![queue.entries[0].id]
            })),
            "what waits still comes off"
        );
        let all = choices_for_all(&queue, &[branch("new"), branch("one")]);
        assert!(set_up(&all[0]) && all.len() == 2, "{all:?}");

        // Only the work of the projects that are taken is marked.
        let mut other = branch("new");
        other.project = "/src/other".into();
        queue.taken = Taken::Projects(vec![other.project.clone()]);
        assert_eq!(labels(&queue, &other), ["Steward", "Steward and merge"]);
        let both = [branch("new"), other.clone()];
        let marks_other = Some(Command::Ask(Request::Mark {
            items: vec![other],
            mode: Mode::Soft,
        }));
        assert_eq!(toggle(&queue, &both), marks_other);
        assert_eq!(choices_for_all(&queue, &both)[0].command, marks_other);
    }

    #[test]
    fn one_key_marks_what_is_not_marked_and_then_takes_it_all_back() {
        let queue = Queue {
            entries: vec![
                entry(branch("runs"), State::Running),
                entry(branch("one"), State::Queued),
                entry(branch("done"), State::Done),
            ],
            ..Default::default()
        };
        let of = |names: &[&str]| {
            let items: Vec<_> = names.iter().map(|name| branch(name)).collect();
            match toggle(&queue, &items) {
                Some(Command::Ask(request)) => Some(request),
                Some(command) => panic!("{command:?}"),
                None => None,
            }
        };
        let mark = |names: &[&str]| {
            Some(Request::Mark {
                items: names.iter().map(|name| branch(name)).collect(),
                mode: Mode::Soft,
            })
        };
        assert_eq!(of(&["runs", "one", "done", "new"]), mark(&["done", "new"]));
        let ids = vec![queue.entries[1].id];
        assert_eq!(of(&["runs", "one"]), Some(Request::Remove { ids }));
        assert_eq!(of(&["runs"]), None);
        assert_eq!(of(&[]), None);

        // One taken up again is to go as far as it was before.
        let mut failed = entry(branch("one"), State::Failed);
        failed.mode = Mode::Merge;
        let queue = Queue {
            entries: vec![failed],
            ..Default::default()
        };
        assert_eq!(
            toggle(&queue, &[branch("one")]),
            Some(Command::Ask(Request::Mark {
                items: vec![branch("one")],
                mode: Mode::Merge,
            }))
        );
    }

    #[test]
    fn several_are_taken_off_together_but_for_those_a_run_has() {
        let queue = Queue {
            entries: vec![
                entry(branch("runs"), State::Running),
                entry(branch("one"), State::Queued),
                entry(branch("done"), State::Done),
            ],
            ..Default::default()
        };
        let all = |names: &[&str]| {
            let items: Vec<_> = names.iter().map(|name| branch(name)).collect();
            choices_for_all(&queue, &items)
        };
        assert_eq!(all(&["runs", "new"]).len(), 2);
        let choices = all(&["runs", "one", "done", "new"]);
        let Some(Command::Ask(Request::Remove { ids })) = &choices[2].command else {
            panic!("{choices:?}");
        };
        let mut expected = vec![queue.entries[1].id, queue.entries[2].id];
        expected.sort_unstable();
        assert_eq!(*ids, expected);
    }

    #[test]
    fn hovering_says_the_mode_who_takes_it_and_why() {
        let mut waits = entry(branch("one"), State::Queued);
        waits.mode = Mode::Merge;
        assert_eq!(
            tip(&waits, None).plain(),
            "Steward and merge\n“Nightly” takes it when its turn comes"
        );
        waits.automation = None;
        assert_eq!(
            tip(&waits, None).plain(),
            "Steward and merge\nNo automation that is on takes it. PR merger can once you set it up"
        );
        waits.queued_by = Some(Uuid::nil().into());
        assert_eq!(
            tip(&waits, None).plain(),
            "Steward and merge\nNo automation that is on takes it. PR merger can once you set it up\nAn agent put it in the queue"
        );
        let mut failed = entry(branch("two"), State::Failed);
        failed.note = Some("Its worktree is gone".into());
        assert_eq!(
            tip(&failed, None).plain(),
            "Steward\n“Nightly” worked on it\nIts worktree is gone"
        );
    }

    #[test]
    fn work_that_nothing_takes_offers_the_pr_merger_first() {
        let waits = |name: &str| Entry {
            automation: None,
            ..entry(branch(name), State::Queued)
        };
        let queue = Queue {
            entries: vec![waits("one"), waits("two"), waits("three")],
            ..Default::default()
        };
        let offered = choices(&queue, &branch("two"));
        assert_eq!(offered[0].command, Some(Command::OpenPrMerger));
        let divided: Vec<_> = offered
            .iter()
            .map(|choice| (choice.label, choice.divided))
            .collect();
        assert_eq!(
            divided,
            [
                ("Set up PR merger", false),
                ("Take next", true),
                ("Move to the end", false),
                ("Steward and merge", true),
                ("Take off the queue", true),
            ]
        );
        let first = choices(&queue, &branch("one"));
        assert_eq!(
            (first[1].label, first[1].divided),
            ("Move to the end", true)
        );
    }

    #[test]
    fn what_can_be_done_follows_from_the_state() {
        let mut starting = entry(branch("starts"), State::Running);
        starting.agent = None;
        let queue = Queue {
            entries: vec![
                entry(branch("runs"), State::Running),
                starting,
                entry(branch("asks"), State::NeedsMe),
                entry(branch("one"), State::Queued),
                entry(branch("two"), State::Queued),
                entry(branch("three"), State::Queued),
                entry(branch("done"), State::Done),
            ],
            ..Default::default()
        };
        assert_eq!(
            labels(&queue, &branch("new")),
            ["Steward", "Steward and merge"]
        );
        // What a run has is neither moved nor taken off, but its run can stop.
        for held in ["runs", "asks"] {
            assert_eq!(
                labels(&queue, &branch(held)),
                ["Open its chat", "Stop its run"]
            );
        }
        assert_eq!(
            choices(&queue, &branch("runs"))[1].command,
            Some(Command::StopRun {
                automation: Uuid::nil(),
                firing: queue.entries[0].firing.unwrap(),
            })
        );
        let starting = choices(&queue, &branch("starts"));
        assert_eq!(starting[0].command, None);
        assert_eq!(starting[1].label, "Stop its run");
        assert_eq!(
            labels(&queue, &branch("one")),
            ["Move to the end", "Steward and merge", "Take off the queue"]
        );
        assert_eq!(
            labels(&queue, &branch("two")),
            [
                "Take next",
                "Move to the end",
                "Steward and merge",
                "Take off the queue"
            ]
        );
        assert_eq!(
            labels(&queue, &branch("three")),
            ["Take next", "Steward and merge", "Take off the queue"]
        );
        assert_eq!(
            labels(&queue, &branch("done")),
            [
                "Open its chat",
                "Steward",
                "Steward and merge",
                "Take off the queue"
            ]
        );
        assert_eq!(
            choices(&queue, &branch("two"))[0].command,
            Some(Command::Ask(Request::Move {
                id: queue.entries[4].id,
                before: Some(queue.entries[3].id),
            }))
        );
    }

    #[test]
    fn the_only_one_that_waits_has_nowhere_to_move() {
        let queue = Queue {
            entries: vec![entry(branch("one"), State::Queued)],
            ..Default::default()
        };
        assert_eq!(
            labels(&queue, &branch("one")),
            ["Steward and merge", "Take off the queue"]
        );
    }

    #[test]
    fn a_lookup_finds_what_the_queue_does() {
        let opened = |name: &str, url: &str| ItemRef {
            pull_request: Some(url.into()),
            ..branch(name)
        };
        let queue = Queue {
            entries: vec![
                entry(
                    opened("a", "https://github.com/Me/App/pull/7"),
                    State::Queued,
                ),
                entry(branch("b"), State::Queued),
            ],
            ..Default::default()
        };
        let lookup = Lookup::new(&queue);
        for item in [
            opened("other", "https://github.com/me/app/pull/7"),
            opened("a", "https://github.com/me/app/pull/8"),
            opened("b", "https://github.com/me/app/pull/9"),
            branch("a"),
            branch("b"),
            branch("c"),
        ] {
            assert_eq!(
                lookup.find(&item).map(|at| &queue.entries[at]),
                queue.of(&item),
                "{item:?}"
            );
        }
    }

    #[test]
    fn an_unavailable_popover_choice_keeps_its_title_reason_and_keyboard_stop() {
        use cosmic::iced::{
            Rectangle, Size,
            advanced::{
                Layout, layout, mouse,
                widget::{Tree, operation},
            },
        };

        let mut starting = entry(branch("starts"), State::Running);
        starting.agent = None;
        let queue = Queue {
            entries: vec![starting],
            ..Default::default()
        };
        let mut menu: Element<'_, Command> =
            popover_choices(choices(&queue, &branch("starts")), |command| command);
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut tree = Tree::new(menu.as_widget());
        let bounds = Rectangle::with_size(Size::new(320.0, 240.0));
        let node = menu.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let a11y =
            menu.as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        let unavailable = a11y
            .root()
            .iter()
            .chain(a11y.children())
            .map(|entry| entry.node())
            .find(|entry| entry.label() == Some("Open its chat") && entry.description().is_some())
            .expect("unavailable steward choice exposes its label and reason");
        assert_eq!(
            unavailable.description(),
            Some("Its agent hasn’t started yet")
        );
        assert!(unavailable.is_disabled());

        #[derive(Default)]
        struct CountFocusables(usize);
        impl operation::Operation for CountFocusables {
            fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn operation::Operation)) {
                operate(self);
            }
            fn focusable(
                &mut self,
                _id: Option<&widget::Id>,
                _bounds: Rectangle,
                _state: &mut dyn operation::Focusable,
            ) {
                self.0 += 1;
            }
        }
        let mut count = CountFocusables::default();
        menu.as_widget_mut()
            .operate(&mut tree, Layout::new(&node), &renderer, &mut count);
        assert_eq!(
            count.0, 2,
            "both the unavailable chat row and Stop its run are keyboard stops"
        );
    }
}
