//! The message box about the work selected in Candidates, which the page of
//! [`page_box`] this module is says all about: the box is there while something
//! is selected, shows what is, and offers to steward it.
//!
//! Sending hands an agent what it needs to find each candidate, with the
//! comments left on it, in one chat beside the list or in one for each.

use super::page_box::{Command, NewChat, Outcome, Page, spelled_out};
use super::*;
use crate::candidates::{
    self as wire,
    items::{Comment, GivenComment, ItemRequest, MAX_ITEMS, Place as CommentPlace, Side},
};
use crate::candidates_ui::{Action as ListAction, Subject};
use crate::work_ui::CardRef;

static COMMANDS: [Command; 2] = [
    Command {
        name: "steward",
        description: "Review and fix until ready to merge",
        words: "Take each of these through review and checks until it is ready to merge. Leave merging to me.",
    },
    Command {
        name: "steward-merge",
        description: "Steward and merge when ready",
        words: "Take each of these through review and checks, then merge it.",
    },
];

#[derive(Default)]
pub(in crate::app) struct State {
    /// The message whose candidates' comments are being read.
    gathering: Option<Gathering>,
    gathered: u64,
    /// What chats that have yet to start are about.
    handed: Vec<Handed>,
    /// Whether the keyboard is on its way from the list to the box, where a
    /// Space typed after the first letters still lands on the row.
    arriving: bool,
}

/// The message as it was when Send was pressed, which is all that goes.
struct Gathering {
    id: u64,
    typed: String,
    attachments: Vec<Attachment>,
    subjects: Vec<Subject>,
    separate: bool,
    mode: PromptMode,
}

/// What a chat on its way is about, to be selected again if it can't start.
struct Handed {
    card: CardId,
    rows: Vec<CardRef>,
    separate: bool,
    comments: Vec<GivenComment>,
}

/// What was left on one candidate.
#[derive(Debug, Clone, Default)]
pub struct Left {
    /// Each with where it is about, oldest first.
    notes: Vec<String>,
    /// Those an agent is recorded to have been given.
    waiting: Vec<GivenComment>,
}

/// What the message box hears back.
#[derive(Debug, Clone)]
pub enum BoxAction {
    /// What was left on the candidates of a message being sent, in their
    /// order.
    Gathered(u64, Result<Vec<Left>, String>),
    /// The comments an agent was given are recorded as such, or not.
    Given(Result<(), String>),
    /// The keyboard has come to the box.
    Arrived,
}

/// The message an agent gets: what was typed, then where each candidate is and
/// what was left on it.
fn message_about(typed: &str, subjects: &[(&Subject, &Left)]) -> String {
    let mut message = spelled_out(&COMMANDS, typed);
    if !message.is_empty() {
        message.push('\n');
    }
    for (subject, left) in subjects {
        message.push_str("\n- ");
        message.push_str(&one_line(&subject.title));
        if let Some(address) = &subject.pull_request {
            message.push_str("\n  Pull request: ");
            message.push_str(address);
        }
        message.push_str(&format!(
            "\n  Branch: {} in {}",
            subject.name, subject.project_name
        ));
        if let Some(worktree) = &subject.worktree {
            message.push_str(&format!("\n  Worktree: {}", worktree.display()));
        }
        if !left.notes.is_empty() {
            message.push_str("\n  Comments:");
            for note in &left.notes {
                message.push_str("\n  - ");
                message.push_str(&note.trim().replace('\n', "\n    "));
            }
        }
    }
    message
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A comment as an agent reads it: where it is about, with what that said, and
/// then what it says.
fn note(comment: &Comment) -> String {
    let place = match &comment.place {
        Some(CommentPlace::File { path, lines, .. }) => {
            let path = path.display();
            match lines {
                Some(lines) => {
                    let mut place = format!("{path}:{}", lines.first);
                    if lines.last != lines.first {
                        place.push_str(&format!("-{}", lines.last));
                    }
                    if lines.side == Side::Old {
                        place.push_str(" (before the change)");
                    }
                    place.push(':');
                    if let Some(quote) = lines.quote.as_deref().map(str::trim_end)
                        && !quote.is_empty()
                    {
                        for line in quote.lines() {
                            place.push_str("\n> ");
                            place.push_str(line);
                        }
                        place.push('\n');
                    } else {
                        place.push(' ');
                    }
                    place
                }
                None => format!("{path}: "),
            }
        }
        Some(CommentPlace::Picture { address, spot, .. }) => match spot {
            Some(spot) => format!(
                "{address}, {}% from the left and {}% from the top: ",
                spot.across, spot.down
            ),
            None => format!("{address}: "),
        },
        Some(CommentPlace::Other) | None => String::new(),
    };
    format!("{place}{}", comment.text)
}

/// What a filed candidate's timeline says was left on it.
fn notes_of(events: Vec<wire::Event>) -> Vec<String> {
    events
        .into_iter()
        .flat_map(|event| match event.kind {
            wire::EventKind::Comment { text, .. } => vec![text],
            wire::EventKind::Feedback { feedback, .. } => match feedback {
                wire::Feedback::Comment(text) => vec![text],
                wire::Feedback::Review(comments) => comments
                    .into_iter()
                    .map(|comment| {
                        format!(
                            "{}:{}: {}",
                            comment.file.display(),
                            comment.line,
                            comment.text
                        )
                    })
                    .collect(),
            },
            _ => Vec::new(),
        })
        .collect()
}

/// Reads what was left on each of `subjects`, off the update thread. A daemon
/// that keeps no comments on listed work has none.
fn read_left(
    client: &mut crate::control::ControlClient,
    authority: &crate::agent_execution::Authority,
    subjects: &[Subject],
) -> Result<Vec<Left>, crate::control::ControlError> {
    let mut left = vec![Left::default(); subjects.len()];
    let items: Vec<_> = subjects
        .iter()
        .enumerate()
        .filter_map(|(index, subject)| Some((index, subject.item.clone()?)))
        .collect();
    for chunk in items.chunks(MAX_ITEMS) {
        let request = ItemRequest::Read {
            items: chunk.iter().map(|(_, item)| item.clone()).collect(),
        };
        let Some(records) = client.candidate_items(authority.clone(), request)? else {
            break;
        };
        for ((index, _), record) in chunk.iter().zip(records) {
            left[*index].notes.extend(record.comments.iter().map(note));
            left[*index].waiting.extend(
                record
                    .comments
                    .iter()
                    .filter(|comment| comment.waits())
                    .map(|comment| GivenComment {
                        id: comment.id,
                        revision: comment.revision,
                    }),
            );
        }
    }
    for (index, subject) in subjects.iter().enumerate() {
        let Some(id) = subject.filed else { continue };
        let mut before = None;
        let mut events = Vec::new();
        loop {
            let response = client.candidates(
                authority.clone(),
                wire::Request::Timeline {
                    id,
                    before,
                    limit: wire::MAX_LIMIT,
                },
            )?;
            let wire::Response::Timeline(page) = response else {
                break;
            };
            events.splice(0..0, page.events);
            before = page.earlier;
            if before.is_none() {
                break;
            }
        }
        left[index].notes.extend(notes_of(events));
    }
    Ok(left)
}

/// The list of candidates, as the page of its box.
#[derive(Debug)]
pub(in crate::app) struct Candidates;

impl Page for Candidates {
    fn key(&self) -> &'static str {
        "candidates"
    }

    fn pane(&self, app: &Cagents) -> Option<CardId> {
        app.utility_card(&CardKind::Work)
    }

    fn offers_box(&self, app: &Cagents) -> bool {
        app.candidates_ui.lists() && app.candidates_ui.selection_len() > 0
    }

    fn about<'a>(&self, app: &'a Cagents) -> Option<Element<'a, Message>> {
        app.candidates_ui
            .lists()
            .then(|| app.candidates_ui.selection_view(app.modal_is_open()))
            .flatten()
            .map(|selected| selected.map(Message::CandidatesUi))
    }

    /// The project of a chat about a selection from several.
    fn works_in(&self, app: &Cagents) -> Option<String> {
        if app.candidates_ui.separate() {
            return None;
        }
        let subjects = app.candidates_ui.subjects();
        let first = subjects.first()?;
        subjects
            .iter()
            .any(|subject| subject.card.project != first.card.project)
            .then(|| format!("Works in {}", first.project_name))
    }

    fn commands(&self) -> &'static [Command] {
        &COMMANDS
    }

    fn keyboard_focus(&self, app: &Cagents) -> Option<widget::Id> {
        app.candidates_ui.keyboard_focus()
    }

    fn send(&self, app: &mut Cagents, target: Target, mode: PromptMode) -> Task<Message> {
        app.gather_for_selection(target, mode)
    }

    fn settled(&self, app: &mut Cagents, card: CardId, outcome: Outcome) -> Task<Message> {
        let handed = &mut app.selection_chat.handed;
        let Some(index) = handed.iter().position(|handed| handed.card == card) else {
            return Task::none();
        };
        let handed = handed.remove(index);
        match outcome {
            Outcome::Started(session) => give_comments(handed.comments, session),
            Outcome::Refused => {
                app.candidates_ui
                    .select_again(&handed.rows, handed.separate);
                app.follow_selection()
            }
            Outcome::Closed => Task::none(),
        }
    }
}

impl Cagents {
    pub(in crate::app) fn update_selection_chat(&mut self, action: BoxAction) -> Task<Message> {
        match action {
            BoxAction::Gathered(id, result) => {
                let Some(gathering) = self
                    .selection_chat
                    .gathering
                    .take_if(|gathering| gathering.id == id)
                else {
                    return Task::none();
                };
                match result {
                    Ok(left) => self.start_selection_chats(gathering, &left),
                    Err(error) => {
                        self.say_in_page_box(
                            &Candidates,
                            format!(
                                "Nothing was sent, as the comments on these candidates can't be read. {error}"
                            ),
                        );
                        Task::none()
                    }
                }
            }
            BoxAction::Arrived => {
                self.selection_chat.arriving = false;
                Task::none()
            }
            BoxAction::Given(result) => {
                if let Err(error) = result {
                    tracing::warn!(%error, "could not record the comments an agent was given");
                }
                Task::none()
            }
        }
    }

    /// The keyboard goes back to the list with what the person does there.
    pub(in crate::app) fn note_list_used(&mut self, action: &ListAction) {
        if matches!(
            action,
            ListAction::Query(_)
                | ListAction::Find
                | ListAction::Step(_)
                | ListAction::Extend(_)
                | ListAction::OpenCurrent
                | ListAction::ToggleCurrent
                | ListAction::ToggleRow(_)
                | ListAction::Click(_)
                | ListAction::Check(_)
                | ListAction::CheckTo(_)
                | ListAction::CheckProject(_)
                | ListAction::CheckFold(_)
                | ListAction::ClearSelection
        ) {
            self.leave_page_box(&Candidates);
        }
    }

    /// Where a chat about `subjects` works: a lone candidate's worktree, and
    /// otherwise the main checkout of the first one's project.
    fn selection_directory(&self, subjects: &[Subject]) -> Option<PathBuf> {
        let first = subjects.first()?;
        let (_, checkout) = self.selection_project(first)?;
        Some(match subjects {
            [lone] => lone.worktree.clone().unwrap_or(checkout),
            _ => checkout,
        })
    }

    /// The project of `subject` and its main checkout, when it takes a chat
    /// from here.
    fn selection_project(&self, subject: &Subject) -> Option<(ProjectId, PathBuf)> {
        let project = (self.sidebar_model.projects.iter())
            .find(|project| project.repository == subject.card.project)?
            .id;
        Some((project, self.quick_chat_checkout(project)?))
    }

    /// Has the box follow what is selected: there while anything is, in the
    /// folder a chat about it works in.
    pub(in crate::app) fn follow_selection(&mut self) -> Task<Message> {
        if self.candidates_ui.selection_len() == 0 {
            self.rest_page_box(&Candidates);
            return Task::none();
        }
        let subjects = self.candidates_ui.subjects();
        self.selection_directory(&subjects)
            .map_or_else(Task::none, |directory| {
                self.follow_page_box(&Candidates, directory)
            })
    }

    /// Puts the keyboard in the box, with `text` typed there. With no box to
    /// write in, Enter opens the row as it does with nothing selected.
    pub(in crate::app) fn write_about_selection(&mut self, text: &str) -> Task<Message> {
        let arrived = Message::SelectionChat(BoxAction::Arrived);
        match self.write_in_page_box(&Candidates, text, arrived) {
            Some(written) => {
                self.selection_chat.arriving = true;
                written
            }
            None if text.is_empty() => self.apply_candidates_action(ListAction::OpenCurrent),
            None => Task::none(),
        }
    }

    /// The Space that `action` selects a row with, typed in the box instead
    /// when it was pressed as part of the message.
    pub(in crate::app) fn space_for_selection(
        &mut self,
        action: &ListAction,
    ) -> Option<Task<Message>> {
        (self.selection_chat.arriving
            && self.page_box_written().is_some()
            && matches!(action, ListAction::ToggleRow(_) | ListAction::ToggleCurrent))
        .then(|| self.write_about_selection(" "))
    }

    /// Reads what was left on the selected candidates, for a message about
    /// them.
    fn gather_for_selection(&mut self, target: Target, mode: PromptMode) -> Task<Message> {
        if self.selection_chat.gathering.is_some() {
            return Task::none();
        }
        let subjects = self.candidates_ui.subjects();
        if subjects.is_empty() {
            self.say_in_chat(
                target.card,
                "What you selected is hidden now. Show it in the list, then send again.",
            );
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        let typed = runtime.composer.text();
        let attachments = runtime.attachments.clone();
        self.selection_chat.gathered += 1;
        let id = self.selection_chat.gathered;
        self.selection_chat.gathering = Some(Gathering {
            id,
            typed,
            attachments,
            subjects: subjects.clone(),
            separate: self.candidates_ui.separate(),
            mode,
        });
        candidates_pane::candidates_request(
            false,
            work_ui::transport::Purpose::Read,
            request_failure::Activity::ViewCandidates,
            move |client, authority| read_left(client, &authority, &subjects),
            move |result| Message::SelectionChat(BoxAction::Gathered(id, result)),
        )
    }

    /// Whether the box still holds the message as it was sent.
    fn selection_message_stands(&self, target: Target, gathering: &Gathering) -> bool {
        let now = self.candidates_ui.subjects();
        self.candidates_ui.separate() == gathering.separate
            && now.len() == gathering.subjects.len()
            && (now.iter())
                .all(|subject| (gathering.subjects.iter()).any(|sent| sent.card == subject.card))
            && self.chat_runtime(target).is_some_and(|runtime| {
                runtime.composer.text() == gathering.typed
                    && runtime.attachments == gathering.attachments
            })
    }

    /// Starts the chat, or a chat for each, now that `left` says what was left
    /// on them. One that can't be placed starts none.
    fn start_selection_chats(&mut self, gathering: Gathering, left: &[Left]) -> Task<Message> {
        let Some(target) = self.page_box_target(&Candidates) else {
            return Task::none();
        };
        if !self.selection_message_stands(target, &gathering) {
            self.say_in_chat(
                target.card,
                "Nothing was sent, as the message or the selection changed meanwhile. Send again.",
            );
            return Task::none();
        }
        let Gathering {
            typed,
            subjects,
            separate,
            mode,
            ..
        } = gathering;
        if self.refuse_workspace_write() || (!separate && self.refuse_launch_in_history_workspace())
        {
            return Task::none();
        }
        let told: Vec<_> = subjects.iter().zip(left).collect();
        let size = if separate { 1 } else { told.len().max(1) };
        let mut chats = Vec::new();
        for group in told.chunks(size) {
            let about: Vec<_> = group
                .iter()
                .map(|(subject, _)| (*subject).clone())
                .collect();
            let placed = about.first().and_then(|first| {
                Some((
                    self.selection_project(first)?.0,
                    self.selection_directory(&about)?,
                ))
            });
            let Some((project, directory)) = placed else {
                let title = about.first().map_or("", |subject| &subject.title);
                self.say_in_chat(
                    target.card,
                    format!(
                        "Nothing was sent, as the project of “{title}” can't be read right now."
                    ),
                );
                return Task::none();
            };
            if self.refuse_in_deleting_worktree(&directory) {
                return Task::none();
            }
            match self.redraft_in(target, directory) {
                Ok(session) => chats.push((group, project, session)),
                Err(note) => {
                    self.say_in_chat(target.card, note);
                    return Task::none();
                }
            }
        }
        let asked = chats.len();
        let (groups, chats): (Vec<_>, Vec<_>) = chats
            .into_iter()
            .map(|(group, project, session)| {
                let chat = NewChat {
                    session,
                    message: message_about(&typed, group),
                    aside: separate.then_some(project),
                };
                (group, chat)
            })
            .unzip();
        let (opened, started) = self.start_from_page_box(&Candidates, mode, chats);
        let handed: Vec<_> = (opened.iter().zip(groups))
            .map(|(card, group)| Handed {
                card: *card,
                rows: group.iter().map(|(about, _)| about.card.clone()).collect(),
                separate,
                comments: (group.iter())
                    .flat_map(|(_, left)| left.waiting.iter().copied())
                    .collect(),
            })
            .collect();
        let gone: Vec<_> = (handed.iter())
            .flat_map(|handed| handed.rows.iter().cloned())
            .collect();
        self.selection_chat.handed.extend(handed);
        self.candidates_ui.handed_over(&gone);
        if opened.len() < asked {
            // The rest stays selected, with its message.
            self.candidates_ui.select_again(&[], separate);
            self.say_in_chat(
                target.card,
                if opened.is_empty() {
                    "Nothing was sent, as a chat can't be opened right now."
                } else {
                    "No chat could be opened for what is still selected. Send again to start the rest."
                },
            );
        }
        let followed = self.follow_selection();
        let settled = self.settle_page_boxes();
        Task::batch([started, followed, settled])
    }
}

/// Records that the agent of `session` was given `comments`, so that they stop
/// waiting for one.
fn give_comments(comments: Vec<GivenComment>, session: TerminalId) -> Task<Message> {
    if comments.is_empty() {
        return Task::none();
    }
    candidates_pane::candidates_request(
        false,
        work_ui::transport::Purpose::Mutation,
        request_failure::Activity::ChangeCandidates,
        move |client, authority| {
            client
                .candidate_items(
                    authority,
                    ItemRequest::Give {
                        comments,
                        session: Some(session),
                    },
                )
                .map(drop)
        },
        |result| Message::SelectionChat(BoxAction::Given(result)),
    )
}

#[cfg(test)]
mod tests;
