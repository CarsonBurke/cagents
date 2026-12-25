//! What the window says of the steward queue wherever its branches and pull
//! requests already are: the state of one that is in it, and what the person
//! can do about it there. The Candidates list, a candidate's page and a pull
//! request's review say and offer the same.

use std::{borrow::Cow, collections::HashMap, path::Path, sync::Arc};

use cosmic::{Element, Theme, iced, widget};
use uuid::Uuid;

use crate::{
    candidates::{
        items::ItemRef,
        steward::{Entry, Mode, Queue, Request, State},
    },
    design,
    github_identity::PullRequestKey,
    interaction::{RichTip, tooltip},
    model::AgentId,
    ui_controls::{Icon, owned, pointer_moves_focus, popover_item},
    work::{Forge, Item, ItemKey, Project, PullRequestState},
};

const MENU_WIDTH: f32 = 280.0;

/// What the person asked for, which the application carries out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Change the queue.
    Ask(Request),
    /// Open the chat of the agent that works or worked on an item.
    OpenAgent(AgentId),
    /// Stop the run that has an item.
    StopRun { automation: Uuid, firing: Uuid },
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

/// What can be done with `item` as the queue has it.
pub fn choices(queue: &Queue, item: &ItemRef) -> Vec<Choice> {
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
    let Some(entry) = queue.of(item) else {
        return vec![mark(Mode::Soft), mark(Mode::Merge)];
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
            .chain([mark(Mode::Soft), mark(Mode::Merge), remove])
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
    let mut choices = Vec::with_capacity(4);
    if first != Some(entry.id) {
        choices.push(Choice {
            label: "Take next",
            detail: "Ahead of everything else that waits",
            icon: Icon::ChevronUp,
            command: to(first),
            divided: false,
        });
    }
    if last != Some(entry.id) {
        choices.push(Choice {
            label: "Move to the end",
            detail: "After everything else that waits",
            icon: Icon::ChevronDown,
            command: to(None),
            divided: false,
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
/// queue: mark them all, and take off those that no run has.
pub fn choices_for_all(queue: &Queue, items: &[ItemRef]) -> Vec<Choice> {
    let mut choices: Vec<_> = [
        (Mode::Soft, "Steward selected"),
        (Mode::Merge, "Steward and merge selected"),
    ]
    .map(|(mode, label)| Choice {
        label,
        detail: mode_detail(mode),
        icon: mode_icon(mode),
        command: Some(Command::Ask(Request::Mark {
            items: items.to_vec(),
            mode,
        })),
        divided: false,
    })
    .into();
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
/// Nothing where an agent has them all.
pub fn toggle(queue: &Queue, items: &[ItemRef]) -> Option<Command> {
    let mut waiting = Vec::new();
    let mut unmarked = Vec::new();
    for item in items {
        match queue.of(item) {
            Some(entry) if entry.is_held() => {}
            Some(entry) if entry.state == State::Queued => waiting.push(entry.id),
            Some(_) | None => unmarked.push(item.clone()),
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
        None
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
        _ => (Mode::Soft.label(), mode_detail(Mode::Soft)),
    }
}

/// What came of the pull request of an entry's work, as far as GitHub was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Landing {
    Merged,
    NotMerged,
    /// None was found from its branch.
    NoneFound,
}

/// How long GitHub may take to list a pull request that was just opened.
const LISTED_WITHIN_MS: u64 = 60 * 1000;

/// What came of the pull request of `item`, which `entry` is about, where that
/// is known. That none was found is said of a branch once GitHub was read after
/// its run; without a branch, nothing says which would be its own.
pub fn landing(entry: &Entry, item: &Item, projects: &[Project]) -> Option<Landing> {
    if let Some(shown) = &item.pull_request {
        // One that lacks some of the work doesn't speak for it.
        ItemRef::of(item).pull_request?;
        return Some(if shown.state == PullRequestState::Merged {
            Landing::Merged
        } else {
            Landing::NotMerged
        });
    }
    if matches!(item.key, ItemKey::Worktree(_)) {
        return None;
    }
    let finished = entry.finished_at_unix_ms?;
    let project = projects
        .iter()
        .find(|project| project.repository == item.project)?;
    let Forge::Synced { at_unix_ms, .. } = &project.forge else {
        return None;
    };
    (entry.item.pull_request.is_none() && *at_unix_ms >= finished.saturating_add(LISTED_WITHIN_MS))
        .then_some(Landing::NoneFound)
}

/// Whether `entry`'s run ended and it was to be merged.
fn was_to_merge(entry: &Entry) -> bool {
    entry.state == State::Done && entry.mode == Mode::Merge
}

/// Whether `entry`'s run finished with work left in the background, which its
/// agent may have been waiting for and which ended with its chat.
fn left_work(entry: &Entry) -> bool {
    entry.state == State::Done
        && entry
            .note
            .as_deref()
            .is_some_and(|note| note.starts_with(crate::automations::STOPPED_WITH_IT))
}

/// An entry's state in a few words, with its place while it waits and whether
/// something besides its turn keeps it waiting. One that was to be merged says
/// whether it is, as far as `landing` tells.
pub fn words(queue: &Queue, entry: &Entry, landing: Option<Landing>) -> Cow<'static, str> {
    let label = entry.state.label();
    if let Some(landing) = landing.filter(|_| was_to_merge(entry)) {
        return match landing {
            Landing::Merged => "Merged".into(),
            Landing::NotMerged => format!("{label} · not merged").into(),
            Landing::NoneFound => format!("{label} · no pull request found").into(),
        };
    }
    if entry.state != State::Queued {
        return if entry.state == State::Running && entry.note.is_some() {
            // Its run has something to say only while it can't go on.
            format!("{label} · held up").into()
        } else if left_work(entry) {
            format!("{label} · background work stopped").into()
        } else {
            label.into()
        };
    }
    let held_up = if entry.automation.is_none() {
        " · no automation on"
    } else if entry.note.is_some() {
        " · held up"
    } else {
        ""
    };
    queue
        .entries
        .iter()
        .filter(|other| other.state == State::Queued)
        .position(|other| other.id == entry.id)
        .map_or(label.into(), |ahead| {
            format!("{label} {}{held_up}", ahead + 1).into()
        })
}

/// The state as a sentence that stands by itself, without its full stop, for
/// the lines about a piece of work.
pub fn sentence(entry: &Entry, landing: Option<Landing>) -> Cow<'static, str> {
    match entry.state {
        State::Queued => {
            let marked = match entry.mode {
                Mode::Soft => "Will be stewarded",
                Mode::Merge => "Will be merged when it’s ready",
            };
            if entry.automation.is_none() {
                format!("{marked} once an automation for it is on").into()
            } else if entry.note.is_some() {
                format!("{marked}, but is held up").into()
            } else {
                marked.into()
            }
        }
        // Its run has something to say only while it can't go on.
        State::Running if entry.note.is_some() => "Stewarding is held up".into(),
        State::Running => "Stewarding".into(),
        State::NeedsMe => "Stewarding needs you".into(),
        State::Done => match landing.filter(|_| was_to_merge(entry)) {
            Some(Landing::Merged) => "Merged".into(),
            Some(Landing::NotMerged) => "Stewarded, but not merged".into(),
            Some(Landing::NoneFound) => "Stewarded, but no pull request was found".into(),
            None if left_work(entry) => "Stewarded, but its background work was stopped".into(),
            None => "Stewarded".into(),
        },
        State::Failed => "Stewarding failed".into(),
    }
}

/// The same with what it is about, for where nothing beside it says that.
pub fn line(queue: &Queue, entry: &Entry, landing: Option<Landing>) -> String {
    format!("{}: {}", entry.mode.label(), words(queue, entry, landing))
}

/// What the state doesn't say by itself: how far it is to be taken, by which
/// automation, and why it is in that state.
pub fn tip(entry: &Entry, landing: Option<Landing>) -> RichTip<'static> {
    let automation = entry.automation.as_ref().map(|it| it.name.as_str());
    let taken = match (entry.state, automation) {
        // The note says what else it waits for.
        (State::Queued, Some(name)) if entry.note.is_some() => {
            Some(format!("“{name}” takes it once it can"))
        }
        (State::Queued, Some(name)) => Some(format!("“{name}” takes it when its turn comes")),
        (State::Queued, None) => Some("No automation that is on takes the queue".to_owned()),
        (State::Running, Some(name)) if entry.agent.is_none() => Some(format!(
            "“{name}” has taken it. Its agent hasn’t started yet"
        )),
        (State::Running, Some(name)) if entry.note.is_some() => {
            Some(format!("“{name}” has taken it and can’t go on yet"))
        }
        (State::Running, Some(name)) => Some(format!("“{name}” is working on it")),
        (State::NeedsMe, Some(name)) if entry.is_held() => {
            Some(format!("“{name}” is working on it and waits for you"))
        }
        (State::Done, Some(name)) if was_to_merge(entry) && landing == Some(Landing::NotMerged) => {
            Some(format!(
                "“{name}” worked on it, and its pull request hasn’t merged. Its chat says how far it came"
            ))
        }
        (State::Done, Some(name)) if was_to_merge(entry) && landing == Some(Landing::NoneFound) => {
            Some(format!(
                "“{name}” worked on it, and cagents found no pull request from its branch. One opened by another account can take half an hour to show. Its chat says how far it came"
            ))
        }
        (State::NeedsMe | State::Done | State::Failed, Some(name)) => {
            Some(format!("“{name}” worked on it"))
        }
        (_, None) => None,
    };
    let mut tip = RichTip::new(entry.mode.label());
    for note in taken.into_iter().chain(entry.note.clone()) {
        tip = tip.note(note);
    }
    tip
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

/// The choices as a popover shows them.
pub fn popover_choices<'a, Message: Clone + 'static>(
    choices: Vec<Choice>,
    message: impl Fn(Command) -> Message,
) -> Element<'a, Message> {
    let mut items = Vec::with_capacity(choices.len() + 1);
    for choice in choices {
        if choice.divided {
            items.push(design::horizontal_rule());
        }
        items.push(match choice.command {
            Some(command) => owned(
                choice.label,
                popover_item(
                    choice.icon.handle(),
                    choice.label,
                    choice.detail,
                    message(command),
                ),
            ),
            None => design::caption(choice.detail)
                .class(cosmic::theme::Text::Custom(design::muted_text))
                .into(),
        });
    }
    pointer_moves_focus(widget::column::with_children(items).width(MENU_WIDTH))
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
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::candidates::steward::Taker;
    use uuid::Uuid;

    pub(crate) fn branch(name: &str) -> ItemRef {
        ItemRef {
            project: "/atlas/.git".into(),
            key: ItemKey::Branch(name.into()),
            pull_request: None,
        }
    }

    /// An entry of `item` in `state`, as an automation called Nightly has it.
    pub(crate) fn entry(item: ItemRef, state: State) -> Entry {
        let runs = state != State::Queued;
        let ended = matches!(state, State::Done | State::Failed);
        Entry {
            id: Uuid::new_v4(),
            item,
            mode: Mode::Soft,
            state,
            queued_at_unix_ms: 1,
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

    /// Beside other sentences about a piece of work, each says by itself what
    /// becomes of it, and what the person asked for.
    #[test]
    fn a_state_is_a_sentence_of_its_own() {
        let of = |mode, state, landing| {
            sentence(
                &Entry {
                    mode,
                    ..entry(branch("one"), state)
                },
                landing,
            )
        };
        for (state, soft, merge) in [
            (
                State::Queued,
                "Will be stewarded",
                "Will be merged when it’s ready",
            ),
            (State::Running, "Stewarding", "Stewarding"),
            (
                State::NeedsMe,
                "Stewarding needs you",
                "Stewarding needs you",
            ),
            (State::Done, "Stewarded", "Stewarded, but not merged"),
            (State::Failed, "Stewarding failed", "Stewarding failed"),
        ] {
            let landing = Some(Landing::NotMerged);
            assert_eq!(of(Mode::Soft, state, landing), soft);
            assert_eq!(of(Mode::Merge, state, landing), merge);
        }
        assert_eq!(
            of(Mode::Merge, State::Done, Some(Landing::Merged)),
            "Merged"
        );
        assert_eq!(of(Mode::Merge, State::Done, None), "Stewarded");

        let mut waiting = entry(branch("one"), State::Queued);
        waiting.note = Some("Its project is closed".into());
        assert_eq!(
            sentence(&waiting, None),
            "Will be stewarded, but is held up"
        );
        waiting.automation = None;
        assert_eq!(
            sentence(&waiting, None),
            "Will be stewarded once an automation for it is on"
        );
    }

    #[test]
    fn one_key_marks_what_is_not_marked_and_then_takes_it_all_back() {
        let queue = Queue {
            entries: vec![
                entry(branch("runs"), State::Running),
                entry(branch("one"), State::Queued),
                entry(branch("done"), State::Done),
            ],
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
            "Steward and merge\nNo automation that is on takes the queue"
        );
        let mut failed = entry(branch("two"), State::Failed);
        failed.note = Some("Its worktree is gone".into());
        assert_eq!(
            tip(&failed, None).plain(),
            "Steward\n“Nightly” worked on it\nIts worktree is gone"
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
}
