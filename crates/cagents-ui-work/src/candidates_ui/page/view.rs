//! How a candidate's page draws: its header and actions, then the tab the
//! user chose.

use std::sync::Arc;

use cosmic::{
    Element,
    iced::{self, Alignment, Length, Padding, widget::text_editor},
    widget,
};

use super::{
    Action, BACK_ID, COMPOSER_ID, DESTINATION_CONTROL_ID, DISMISS_CONTROL_ID, DRAFT_ID,
    Destination, FILES_ID, Line, Load, Page, PageTab, STEWARD_CONTROL_ID, UNHEARD,
};
use crate::{
    agent::Provider,
    agent_execution::mailbox::State as MailboxState,
    candidates::{
        Candidate, Event, EventKind, Feedback, FeedbackDelivery, FeedbackDestination,
        SessionStatus, State as CandidateState, StewardMode, items::ItemRef, steward::Queue,
    },
    candidates_ui::{Facts, branches, git, state_look},
    design::{self, Tone, space},
    diff_view::{DiffPalette, DiffRowKind, RenderedDiff, styled_line_spans},
    live_read::Retry,
    repository::{ChangeArea, ChangeKind},
    steward_ui,
    ui_controls::{
        Close, Icon, badge, icon_button, owned, placeholder, pointer_moves_focus, popover,
        popover_choice, popover_item,
    },
};

/// The key that sends what is being written.
const SEND_CHORD: &str = if cfg!(target_os = "macos") {
    "Cmd+Enter"
} else {
    "Ctrl+Enter"
};

/// What the page needs of the window to draw.
#[derive(Clone, Copy)]
pub(in crate::candidates_ui) struct Context<'a> {
    pub facts: &'a Facts,
    pub unusable: &'a [Provider],
    pub modal_open: bool,
    pub now_ms: u64,
    /// Whether the candidate's repository is on this computer.
    pub local: bool,
    pub daemon_health: &'a crate::daemon_health::State,
    /// The steward queue, where the daemon has one, and the branch or pull
    /// request this was filed from, which it would take.
    pub steward: Option<(&'a Queue, &'a crate::work::Item)>,
    /// The projects of the Work board.
    pub projects: &'a [crate::work::Project],
    /// The pull request opened from a branch since the branch was opened here.
    pub pull_request: Option<u64>,
}

const TIMELINE_ESTIMATE: f32 = 48.0;
const DIFF_FONT: f32 = 12.0;
const DIFF_LINE: f32 = 18.0;
const GUTTER: f32 = 40.0;
const DESTINATION_WIDTH: f32 = 320.0;
/// How long feedback may say it is sending before it is offered again: a
/// daemon that stopped mid-send leaves it so.
const STUCK_PENDING_MS: u64 = 60_000;
/// A composer as tall as a few lines of feedback.
const COMPOSER_HEIGHT: f32 = 96.0;

fn link<'a>(label: impl Into<String>, action: Option<Action>) -> Element<'a, Action> {
    widget::button::custom(
        design::caption(label.into())
            .class(cosmic::theme::Text::Custom(design::accent_text))
            .wrapping(iced::widget::text::Wrapping::None),
    )
    .padding(0)
    .class(cosmic::theme::Button::Text)
    .on_press_maybe(action)
    .into()
}

fn muted<'a>(text: impl Into<String>) -> iced::widget::Text<'a, cosmic::Theme, cosmic::Renderer> {
    design::caption(text.into()).class(cosmic::theme::Text::Custom(design::muted_text))
}

/// What a branch that changes nothing says, naming its base as a person does.
fn no_changes(candidate: &Candidate) -> String {
    let base = git::short_ref(&candidate.base_branch);
    format!(
        "No changes against {}",
        base.strip_prefix("origin/").unwrap_or(base)
    )
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

impl Page {
    /// The identity of a control of this page, which a branch's page may be
    /// on screen beside.
    fn control(&self, name: &'static str) -> widget::Id {
        if self.branch {
            widget::Id::new(format!("{name}.{}", self.id))
        } else {
            widget::Id::new(name)
        }
    }

    fn gated(&self, context: Context<'_>, action: Action) -> Option<Action> {
        (!context.modal_open).then_some(action)
    }

    pub(in crate::candidates_ui) fn view<'a>(
        &'a self,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let back = icon_button(Icon::ChevronLeft, "Back to candidates")
            .chord(Some("Escape"))
            .id(self.control(BACK_ID))
            .on_press_maybe(self.gated(context, Action::Back));
        let Some(candidate) = &self.candidate else {
            let body: Element<'a, Action> = match self.read.error() {
                Some(error) => crate::live_read::failed(
                    "This candidate couldn’t be read",
                    error,
                    Retry::of(&self.read, self.gated(context, Action::RetryRead)),
                    context.daemon_health,
                )
                .into(),
                None => widget::container(crate::ui_controls::activity_spinner(
                    20.0,
                    design::muted_color,
                ))
                .center(Length::Fill)
                .into(),
            };
            return widget::column::with_children(vec![
                widget::container(back)
                    .padding(Padding::from([space::S, space::L]))
                    .into(),
                design::horizontal_rule(),
                body,
            ])
            .into();
        };
        let body = match self.tab {
            PageTab::Conversation => self.conversation(candidate, context),
            PageTab::Commits => self.commits_view(candidate, context),
            PageTab::Files => self.files_view(candidate, context),
        };
        widget::column::with_children(vec![
            self.header(candidate, back.into(), context),
            design::horizontal_rule(),
            body,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    /// The candidate's title, state and places, who filed it, what can be
    /// done with it, and the tabs.
    fn header<'a>(
        &'a self,
        candidate: &'a Candidate,
        back: Element<'a, Action>,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let title = widget::row::with_children(vec![
            back,
            design::title(candidate.title.as_str())
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .width(Length::Fill)
                .into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center);
        let (_, color, label) = state_look(&candidate.state);
        let mut facts: Vec<Element<'a, Action>> = Vec::new();
        // A branch's row says how its work stands.
        if !self.branch {
            facts.push(badge(label, Tone::Themed(color)));
        }
        facts.push(crate::interaction::tooltip(
            design::caption(branches(candidate))
                .font(cosmic::iced::Font::MONOSPACE)
                .wrapping(iced::widget::text::Wrapping::None),
            format!(
                "{} in {}",
                branches(candidate),
                context.facts.project_name(&candidate.project)
            ),
        ));
        if !self.branch {
            facts.extend(self.provenance(candidate, context));
        }
        let facts = widget::row::with_children(facts)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap();
        let beneath_title = |line: Element<'a, Action>| -> Element<'a, Action> {
            widget::container(line)
                .padding(Padding {
                    left: design::PRIMARY_CONTROL_SIZE + space::S,
                    ..Padding::ZERO
                })
                .into()
        };
        let actions = if self.branch {
            self.open_worktree(context)
        } else {
            Some(self.actions(candidate, context))
        };
        let mut lines = vec![title.into(), beneath_title(facts.into())];
        lines.extend(self.new_pull_request(context).map(beneath_title));
        lines.extend(actions.map(beneath_title));
        if let Some(notice) = &self.notice {
            lines.push(
                design::caption(notice.as_str())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .width(Length::Fill)
                    .into(),
            );
        }
        lines.extend(self.failure(context));
        if let Some(error) = self.read.error() {
            lines.push(crate::live_read::stale_notice(
                "this candidate",
                self.read.read_ms(),
                context.now_ms,
                error,
                Retry::of(&self.read, self.gated(context, Action::RetryRead)),
                context.daemon_health,
            ));
        }
        if let Some((error, read_ms, reading)) = self.stale_branch() {
            let retry = if reading {
                Retry::Trying
            } else {
                self.gated(context, Action::RetryRead)
                    .map_or(Retry::Blocked, Retry::Ready)
            };
            lines.push(crate::live_read::stale_notice(
                "this branch",
                read_ms,
                context.now_ms,
                error,
                retry,
                context.daemon_health,
            ));
        }
        lines.push(self.tabs(context));
        widget::container(widget::column::with_children(lines).spacing(space::S))
            .padding(Padding {
                top: space::S,
                bottom: 0.0,
                left: space::L,
                right: space::L,
            })
            .width(Length::Fill)
            .into()
    }

    /// Feedback that failed, and what can be done about it. It is in the
    /// header as a review is sent from Files changed, where the composer
    /// isn't shown.
    fn failure<'a>(&'a self, context: Context<'a>) -> Option<Element<'a, Action>> {
        let (outgoing, error) = self.failed.as_ref()?;
        let trouble = if error == UNHEARD {
            format!("This may have been sent: {UNHEARD}")
        } else {
            // The answer can be what was lost, once it had arrived.
            format!(
                "This may not have arrived: {}",
                design::failure_cause(error)
            )
        };
        let mut row = vec![
            design::caption(trouble)
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .width(Length::Fill)
                .into(),
            crate::ui_controls::button::secondary("Try again")
                .on_press_maybe(self.gated(context, Action::Retry))
                .into(),
        ];
        // A stopped author cannot take it; a new session in its worktree
        // can.
        if matches!(outgoing.destination, FeedbackDestination::Author) {
            row.push(
                crate::ui_controls::button::primary("Send to a new chat")
                    .on_press_maybe(self.gated(context, Action::SendElsewhere))
                    .into(),
            );
        }
        row.push(
            icon_button(Icon::Close, "Dismiss this error")
                .compact()
                .on_press_maybe(self.gated(context, Action::DismissFailure))
                .into(),
        );
        Some(
            widget::row::with_children(row)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        )
    }

    /// Who filed the candidate, in which channel, and when, each a way
    /// there.
    fn provenance<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Vec<Element<'a, Action>> {
        let age = crate::work_ui::ago(context.now_ms, candidate.created_ms);
        let Some(author) = &candidate.author else {
            return vec![muted(format!("Filed by you {age}")).into()];
        };
        let name = super::super::author_name(candidate, &self.sessions)
            .unwrap_or_else(|| "An agent".to_owned());
        let mut parts = vec![
            muted("Filed by").into(),
            crate::interaction::tooltip(
                link(name, self.gated(context, Action::OpenCreatingTurn)),
                if author.transcript_item.is_some() {
                    "Open the chat at the turn that filed this"
                } else {
                    "Open the chat that filed this"
                },
            ),
        ];
        if let Some(channel) = author.channel {
            let title = context
                .facts
                .channels
                .get(&channel)
                .map_or("its channel", String::as_str);
            parts.push(muted("in").into());
            parts.push(link(
                title.to_owned(),
                self.gated(context, Action::GoToChannel(channel)),
            ));
        }
        parts.push(muted(age).into());
        if candidate.session_ended {
            parts.push(muted("· its chat has ended").into());
        }
        parts
    }

    /// Says that a branch has a pull request by now, which has a page of its
    /// own, and opens that.
    fn new_pull_request<'a>(&'a self, context: Context<'a>) -> Option<Element<'a, Action>> {
        let number = context.pull_request?;
        Some(
            widget::row::with_children(vec![
                design::caption(format!("This branch now has pull request #{number}")).into(),
                crate::ui_controls::button::secondary("Open pull request")
                    .icon(Icon::PullRequest.handle())
                    .on_press_maybe(self.gated(context, Action::OpenPullRequest))
                    .into(),
            ])
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap()
            .into(),
        )
    }

    /// The way to the checkout of a branch nothing was filed from.
    fn open_worktree<'a>(&'a self, context: Context<'a>) -> Option<Element<'a, Action>> {
        self.worktree()?;
        Some(
            crate::ui_controls::button::secondary("Open worktree")
                .icon(Icon::OpenFolder.handle())
                .on_press_maybe(self.gated(context, Action::OpenWorktree))
                .into(),
        )
    }

    /// The page's actions: open its pull request, open its channel, and
    /// dismiss it.
    fn actions<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let mut actions: Vec<Element<'a, Action>> = Vec::new();
        let pull_request = context.facts.pull_requests.get(&candidate.worktree);
        match (&candidate.state, pull_request) {
            (CandidateState::Promoted { pull_request }, _) => actions.push(
                crate::ui_controls::button::primary("View pull request")
                    .icon(Icon::PullRequest.handle())
                    .on_press_maybe(self.gated(
                        context,
                        Action::ViewPullRequest {
                            number: None,
                            url: pull_request.clone(),
                        },
                    ))
                    .into(),
            ),
            (_, Some(pull_request)) => actions.push(
                crate::ui_controls::button::primary(format!(
                    "View pull request #{}",
                    pull_request.number
                ))
                .icon(Icon::PullRequest.handle())
                .on_press_maybe(self.gated(
                    context,
                    Action::ViewPullRequest {
                        number: Some(pull_request.number),
                        url: pull_request.url.clone(),
                    },
                ))
                .into(),
            ),
            (CandidateState::Discarded, None) => {}
            (_, None) => {
                let ready = !candidate.worktree_gone
                    && context.facts.worktrees.contains(&candidate.worktree)
                    && context.local;
                let button = crate::ui_controls::button::primary("Open pull request…")
                    .icon(Icon::PullRequest.handle())
                    .on_press_maybe(
                        ready
                            .then_some(Action::OpenPullRequest)
                            .and_then(|action| self.gated(context, action)),
                    );
                actions.push(if ready {
                    button.into()
                } else {
                    crate::interaction::tooltip(
                        button,
                        if candidate.worktree_gone {
                            "Its worktree was deleted, so there is no checkout to open a pull request from"
                        } else {
                            "Open its project in this window to open a pull request"
                        },
                    )
                });
            }
        }
        actions.push(crate::interaction::tooltip(
            crate::ui_controls::button::secondary(if self.ensuring_channel {
                "Opening channel…"
            } else {
                "Open channel"
            })
            .icon(Icon::Channel.handle())
            .on_press_maybe(
                (!self.ensuring_channel)
                    .then_some(Action::OpenChannel)
                    .and_then(|action| self.gated(context, action)),
            ),
            if candidate.channel.is_some() {
                "Go to the candidate’s channel"
            } else {
                "Create a channel for the candidate and go to it; no agent starts"
            },
        ));
        if let Some((queue, item)) = context.steward {
            actions.push(self.steward_menu(queue, item, context));
        }
        if crate::candidates_ui::rows::is_open(&candidate.state) {
            actions.push(self.dismiss_menu(candidate, context));
        }
        widget::row::with_children(actions)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap()
            .into()
    }

    /// The work's state in the steward queue, over what can be done with it
    /// there.
    fn steward_menu<'a>(
        &'a self,
        queue: &'a Queue,
        item: &crate::work::Item,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let open = self.menu == Some(STEWARD_CONTROL_ID);
        let named = &ItemRef::of(item);
        let entry = queue.of(named);
        let landing = entry.and_then(|entry| steward_ui::landing(entry, item, context.projects));
        let button = crate::ui_controls::button::secondary(entry.map_or_else(
            || "Steward".to_owned(),
            |entry| steward_ui::line(queue, entry, landing),
        ))
        .icon(Icon::Agent.handle())
        .id(widget::Id::new(STEWARD_CONTROL_ID))
        .on_press_maybe(self.gated(context, Action::StewardMenu(!open)));
        let anchor = match entry {
            Some(entry) => crate::interaction::tooltip(button, steward_ui::tip(entry, landing)),
            None => button.into(),
        };
        let content = (open && !context.modal_open).then(|| {
            steward_ui::popover_choices(steward_ui::choices(queue, named), Action::Steward)
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            Close::new(
                Action::StewardMenu(false),
                widget::Id::new(STEWARD_CONTROL_ID),
                Action::Dismiss,
            ),
        )
    }

    fn dismiss_menu<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let open = self.menu == Some(DISMISS_CONTROL_ID);
        let anchor = crate::ui_controls::button::secondary(if self.discarding {
            "Dismissing…"
        } else {
            "Dismiss"
        })
        .icon(Icon::ClosedPullRequest.handle())
        .id(widget::Id::new(DISMISS_CONTROL_ID))
        .on_press_maybe(
            (!self.discarding)
                .then_some(Action::DismissMenu(!open))
                .and_then(|action| self.gated(context, action)),
        );
        let content = (open && !context.modal_open).then(|| {
            let mut items: Vec<Element<'a, Action>> = vec![
                popover_item(
                    Icon::ClosedPullRequest.handle(),
                    "Dismiss",
                    "Close the candidate; its branch and worktree stay",
                    Action::Discard {
                        delete_worktree: false,
                    },
                )
                .into(),
            ];
            if !candidate.worktree_gone && context.facts.worktrees.contains(&candidate.worktree) {
                items.push(
                    popover_item(
                        Icon::Delete.handle(),
                        "Dismiss and delete worktree…",
                        "",
                        Action::Discard {
                            delete_worktree: true,
                        },
                    )
                    .into(),
                );
            }
            pointer_moves_focus(widget::column::with_children(items).width(DESTINATION_WIDTH))
        });
        popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            Close::new(
                Action::DismissMenu(false),
                widget::Id::new(DISMISS_CONTROL_ID),
                Action::Dismiss,
            ),
        )
    }

    fn tabs<'a>(&'a self, context: Context<'a>) -> Element<'a, Action> {
        let events = self.events.len();
        let commits = self.commits.ready().map(|log| log.commits.len());
        let files = self
            .comparison
            .ready()
            .map(|comparison| comparison.files.len() + comparison.omitted);
        let tab =
            |tab: PageTab, label: &'static str, description: &'static str, count: Option<usize>| {
                crate::ui_controls::ViewTab {
                    label: label.into(),
                    description: description.into(),
                    count: count.map(|count| {
                        (
                            count.to_string().into(),
                            crate::ui_controls::CountTone::Neutral,
                        )
                    }),
                    selected: self.tab == tab,
                    id: None,
                    on_press: (self.tab != tab)
                        .then_some(Action::Tab(tab))
                        .and_then(|action| self.gated(context, action)),
                }
            };
        let mut tabs = Vec::with_capacity(3);
        if !self.branch {
            tabs.push(tab(
                PageTab::Conversation,
                "Conversation",
                "What happened, and feedback to agents",
                (events > 0).then_some(events),
            ));
        }
        tabs.push(tab(
            PageTab::Commits,
            "Commits",
            "The commits its base does not have",
            commits,
        ));
        tabs.push(tab(
            PageTab::Files,
            "Files changed",
            if self.branch {
                "What it changes, and what isn’t committed"
            } else {
                "What it changes, where you can comment on lines"
            },
            files,
        ));
        crate::ui_controls::view_tabs(tabs, true)
    }

    /// The description and timeline, then the composer.
    fn conversation<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let mut entries = vec![Entry::Description];
        if self.earlier.is_some() {
            entries.push(Entry::Earlier);
        }
        entries.extend(
            self.events
                .values()
                .filter(|event| !matches!(event.kind, EventKind::Created))
                .map(Entry::Event),
        );
        let keys = entries
            .iter()
            .map(|entry| match entry {
                Entry::Description => u64::MAX,
                Entry::Earlier => u64::MAX - 1,
                Entry::Event(event) => event.sequence as u64,
            })
            .collect();
        // Only the entries in view are built, however long the timeline.
        let timeline = crate::ui_controls::culled_column(keys, move |index| match entries[index] {
            Entry::Description => self.description_card(candidate),
            Entry::Earlier => widget::container(
                crate::ui_controls::button::quiet(if self.reading_earlier {
                    "Reading earlier events…"
                } else {
                    "Show earlier events"
                })
                .on_press_maybe(
                    (!self.reading_earlier)
                        .then_some(Action::Earlier)
                        .and_then(|action| self.gated(context, action)),
                ),
            )
            .center_x(Length::Fill)
            .into(),
            Entry::Event(event) => self
                .event(candidate, event, context)
                .unwrap_or_else(|| widget::Space::new().height(0).into()),
        })
        .spacing(space::S)
        .estimate(TIMELINE_ESTIMATE);
        let scroll =
            crate::interaction::overflow_fade_y(
                widget::scrollable(widget::container(timeline).padding(
                    design::with_vertical_rail(Padding::from([space::M, space::L])),
                ))
                .id(widget::Id::new(format!(
                    "candidates.timeline.{}",
                    candidate.id
                )))
                .anchor_bottom()
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            );
        widget::column::with_children(vec![
            scroll,
            design::horizontal_rule(),
            self.composer(candidate, context),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    /// What the filer wrote about the candidate, first in its timeline.
    fn description_card<'a>(&'a self, candidate: &'a Candidate) -> Element<'a, Action> {
        let description: Element<'a, Action> = if candidate.description.trim().is_empty() {
            muted("No description.").into()
        } else {
            let theme = cosmic::theme::active();
            crate::code_fence::view(
                &self.description,
                design::markdown_settings(&theme, design::text_body()),
                &self.fences,
            )
            .map(|uri| Action::OpenUrl(uri.to_string()))
        };
        let author = match &candidate.author {
            Some(_) => super::super::author_name(candidate, &self.sessions)
                .unwrap_or_else(|| "An agent".to_owned()),
            None => "You".to_owned(),
        };
        crate::ui_controls::comment_card(
            &author,
            &rfc3339(candidate.created_ms),
            description,
            widget::Space::new().into(),
        )
    }

    /// One event of the timeline, or nothing for one the header already
    /// says.
    fn event<'a>(
        &'a self,
        candidate: &'a Candidate,
        event: &'a Event,
        context: Context<'a>,
    ) -> Option<Element<'a, Action>> {
        let calendar = crate::ui_controls::Calendar::at_unix_ms(context.now_ms);
        let at = Some(event.at_ms)
            .filter(|at| *at != 0)
            .and_then(crate::ui_controls::timestamp_ms);
        let note = |icon: Icon, parts: Vec<Element<'a, Action>>| -> Element<'a, Action> {
            let mut row = vec![
                widget::container(widget::icon(icon.handle()).size(design::COMPACT_ICON_SIZE + 2))
                    .center_x(Length::Fixed(24.0))
                    .into(),
            ];
            // What happened wraps within the row; its age stays at the end.
            row.push(
                widget::container(
                    widget::row::with_children(parts)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .wrap(),
                )
                .width(Length::Fill)
                .into(),
            );
            row.extend(at.map(|at| crate::ui_controls::time_caption(&calendar, at)));
            widget::row::with_children(row)
                .spacing(space::XS)
                .align_y(Alignment::Center)
                .into()
        };
        let session_name = |session: Option<crate::model::TerminalId>| -> String {
            session
                .and_then(|session| {
                    self.sessions
                        .iter()
                        .find(|known| known.id == session)
                        .and_then(|known| {
                            known
                                .title
                                .clone()
                                .or_else(|| known.provider.map(|p| p.label().to_owned()))
                        })
                })
                .unwrap_or_else(|| "An agent".to_owned())
        };
        Some(match &event.kind {
            EventKind::Created => return None,
            EventKind::Edited => note(
                Icon::Edit,
                vec![muted("The title or description changed").into()],
            ),
            EventKind::StateChanged(state) => {
                let (icon, _, label) = state_look(state);
                note(
                    icon,
                    vec![muted(format!("Marked {}", label.to_lowercase())).into()],
                )
            }
            EventKind::Commit { oid } => {
                let subject = self
                    .subjects
                    .get(oid)
                    .map_or("A commit", |commit| commit.subject.as_str());
                note(
                    Icon::Commit,
                    vec![
                        crate::ui_controls::FadeText::caption(subject)
                            .width(Length::Shrink)
                            .into(),
                        design::caption(short(oid).to_owned())
                            .font(cosmic::iced::Font::MONOSPACE)
                            .class(cosmic::theme::Text::Custom(design::muted_text))
                            .into(),
                    ],
                )
            }
            EventKind::Comment { session, text } => {
                let body = self.markdown_body(event.sequence, text);
                let open: Element<'a, Action> = match session {
                    Some(session) => link(
                        "Open chat",
                        self.gated(context, Action::OpenSession(*session)),
                    ),
                    None => widget::Space::new().into(),
                };
                crate::ui_controls::comment_card(
                    &match session {
                        Some(_) => session_name(*session),
                        None => "You".to_owned(),
                    },
                    &rfc3339(event.at_ms),
                    body,
                    open,
                )
            }
            EventKind::Feedback {
                feedback,
                destination,
                delivery,
                ..
            } => self.feedback_card(candidate, event, feedback, destination, delivery, context),
            EventKind::SessionLinked {
                session, status, ..
            } => {
                let mut parts = vec![
                    design::caption(session_name(*session)).into(),
                    muted(match status {
                        SessionStatus::Pending => "hasn’t started yet",
                        SessionStatus::Running => "joined this candidate",
                        SessionStatus::Ended if session.is_none() => "never started",
                        SessionStatus::Ended => "worked on this; its chat has ended",
                    })
                    .into(),
                ];
                if let Some(session) = session {
                    parts.push(link(
                        "Open chat",
                        self.gated(context, Action::OpenSession(*session)),
                    ));
                }
                note(Icon::Chat, parts)
            }
            EventKind::StewardingQueued { mode, .. } => note(
                Icon::CheckRunning,
                vec![
                    muted(match mode {
                        StewardMode::Soft => "Queued for an agent to steward",
                        StewardMode::Merge => "Queued for an agent to steward and merge",
                    })
                    .into(),
                ],
            ),
            EventKind::StewardingFinished { detail, .. } => note(
                Icon::Check,
                vec![
                    muted(match detail {
                        Some(detail) => format!("Stewarding ended: {detail}"),
                        None => "Stewarding ended".to_owned(),
                    })
                    .into(),
                ],
            ),
            EventKind::PullRequestOpened { url } => note(
                Icon::PullRequest,
                vec![
                    muted("Opened a pull request").into(),
                    link(
                        pull_request_label(url),
                        self.gated(
                            context,
                            Action::ViewPullRequest {
                                number: None,
                                url: url.clone(),
                            },
                        ),
                    ),
                ],
            ),
        })
    }

    fn markdown_body<'a>(&'a self, sequence: i64, text: &'a str) -> Element<'a, Action> {
        match self.markdown.get(&sequence) {
            Some(items) => {
                let theme = cosmic::theme::active();
                crate::code_fence::view(
                    items,
                    design::markdown_settings(&theme, design::text_body()),
                    &self.fences,
                )
                .map(|uri| Action::OpenUrl(uri.to_string()))
            }
            None => design::body(text).into(),
        }
    }

    /// Whether the timeline says that `agent` started. An older daemon tells
    /// it only there, not on the feedback the agent was started for.
    pub(super) fn has_begun(&self, agent: crate::model::AgentId) -> bool {
        self.events.values().any(|event| {
            matches!(event.kind, EventKind::SessionLinked {
                agent: Some(linked),
                status: SessionStatus::Running | SessionStatus::Ended,
                ..
            } if linked == agent)
        })
    }

    /// Feedback the user sent: what, to whom, and whether it arrived.
    fn feedback_card<'a>(
        &'a self,
        candidate: &'a Candidate,
        event: &'a Event,
        feedback: &'a Feedback,
        destination: &'a FeedbackDestination,
        delivery: &'a FeedbackDelivery,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let to = match destination {
            FeedbackDestination::Author => format!(
                "to {}",
                super::super::author_name(candidate, &self.sessions)
                    .unwrap_or_else(|| "the authoring agent".to_owned())
            ),
            FeedbackDestination::NewSession { provider, .. } => match provider {
                Some(provider) => format!("to a new {} session", provider.label()),
                None => "to a new chat".to_owned(),
            },
        };
        let body: Element<'a, Action> = match feedback {
            Feedback::Comment(text) => self.markdown_body(event.sequence, text),
            Feedback::Review(comments) => widget::column::with_children(
                comments
                    .iter()
                    .map(|comment| {
                        widget::column::with_children(vec![
                            design::caption(format!("{}:{}", comment.file.display(), comment.line))
                                .font(cosmic::iced::Font::MONOSPACE)
                                .class(cosmic::theme::Text::Custom(design::muted_text))
                                .into(),
                            design::body(comment.text.as_str()).into(),
                        ])
                        .spacing(space::XXS)
                        .into()
                    })
                    .collect::<Vec<_>>(),
            )
            .spacing(space::S)
            .into(),
        };
        let (status, tone, session): (String, fn(&cosmic::Theme) -> iced::Color, _) = match delivery
        {
            FeedbackDelivery::Pending => ("Sending".to_owned(), design::muted_color, None),
            FeedbackDelivery::Sent { .. } => ("Submitted".to_owned(), design::muted_color, None),
            FeedbackDelivery::AuthorMailbox { state, .. } => {
                let (label, tone): (_, fn(&cosmic::Theme) -> iced::Color) = match state {
                    Some(MailboxState::Pending) => ("Queued", design::muted_color),
                    Some(MailboxState::Delivered) => ("Delivered", design::success_color),
                    Some(MailboxState::Read) => ("Read", design::success_color),
                    None => ("Message unavailable", design::warning_color),
                };
                (label.to_owned(), tone, None)
            }
            FeedbackDelivery::Started {
                agent,
                session: None,
            } if !self.has_begun(*agent) => {
                ("Waiting to start".to_owned(), design::muted_color, None)
            }
            FeedbackDelivery::Started { session, .. } => {
                ("Started a chat".to_owned(), design::success_color, *session)
            }
            FeedbackDelivery::Failed(reason) => (
                format!("Not delivered: {reason}"),
                design::warning_color,
                None,
            ),
            FeedbackDelivery::FailedToStart { reason, .. } => (
                format!("Couldn’t start: {reason}"),
                design::warning_color,
                None,
            ),
        };
        let mut actions = vec![crate::interaction::tooltip(
            badge(
                match delivery {
                    FeedbackDelivery::Failed(_) | FeedbackDelivery::FailedToStart { .. } => {
                        "Not delivered".to_owned()
                    }
                    _ => status.clone(),
                },
                Tone::Themed(tone),
            ),
            match delivery {
                FeedbackDelivery::AuthorMailbox {
                    state: Some(MailboxState::Pending),
                    ..
                } => "Waiting in the author’s mailbox".to_owned(),
                FeedbackDelivery::AuthorMailbox { state: None, .. } => {
                    "The mailbox no longer has this message".to_owned()
                }
                _ => status,
            },
        )];
        // The answer to feedback is in the chat it went to.
        let to_author = matches!(
            delivery,
            FeedbackDelivery::Sent { .. } | FeedbackDelivery::AuthorMailbox { state: Some(_), .. }
        ) && matches!(destination, FeedbackDestination::Author);
        let session = session.or_else(|| {
            let filed_by = candidate.author.as_ref().filter(|_| to_author)?;
            // An author started again since goes on in another session.
            Some(
                super::super::author(candidate, &self.sessions)
                    .map_or(filed_by.session, |author| author.id),
            )
        });
        if let Some(session) = session {
            actions.push(link(
                "Open chat",
                self.gated(context, Action::OpenSession(session)),
            ));
        }
        // Feedback that did not arrive, or that a stopped daemon left
        // sending, can be sent again; the same identity settles it once.
        let stuck = match delivery {
            FeedbackDelivery::Failed(_)
            | FeedbackDelivery::FailedToStart { .. }
            | FeedbackDelivery::AuthorMailbox { state: None, .. } => true,
            FeedbackDelivery::Pending => {
                context.now_ms.saturating_sub(event.at_ms) > STUCK_PENDING_MS
            }
            _ => false,
        };
        if stuck && self.sending.is_none() {
            actions.push(link(
                "Try again",
                self.gated(context, Action::Resend(event.sequence)),
            ));
            if matches!(destination, FeedbackDestination::Author) {
                actions.push(link(
                    "Send to a new chat",
                    self.gated(context, Action::Redirect(event.sequence)),
                ));
            }
        }
        let title = match feedback {
            Feedback::Comment(_) => format!("You wrote {to}"),
            Feedback::Review(comments) => format!(
                "You sent a review of {} {to}",
                match comments.len() {
                    1 => "1 line".to_owned(),
                    count => format!("{count} lines"),
                }
            ),
        };
        crate::ui_controls::comment_card(
            &title,
            &rfc3339(event.at_ms),
            body,
            widget::row::with_children(actions)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into(),
        )
    }

    /// Where feedback is written, who it goes to, and Send.
    fn composer<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let sending = self.sending.is_some();
        let selected = self.composer.selection_span().selection.is_some();
        let mut editor = crate::ui_controls::field::TextEditor::new("Feedback", &self.composer)
            .id(widget::Id::new(COMPOSER_ID))
            .placeholder("Tell the agent what to change, or ask it something (c)")
            .padding(space::S)
            .height(Length::Fixed(COMPOSER_HEIGHT))
            .key_binding(move |press| {
                composer_key_binding_for(press, selected, cfg!(target_os = "macos"))
            });
        if !sending && !context.modal_open {
            editor = editor.on_action(Action::Compose);
        }
        let empty = self.composer.text().trim().is_empty();
        let send = crate::ui_controls::button::primary(if sending { "Sending…" } else { "Send" })
            .icon(Icon::Send.handle())
            .on_press_maybe(
                (!sending && !empty)
                    .then_some(Action::Send)
                    .and_then(|action| self.gated(context, action)),
            );
        let (picker, menu) = self.destination_picker(candidate, context);
        let mut footer: Vec<Element<'a, Action>> = vec![
            muted("To").into(),
            picker,
            widget::Space::new().width(Length::Fill).into(),
        ];
        let review_comments = self.review_comment_count();
        if review_comments > 0 {
            footer.push(
                crate::ui_controls::button::secondary(format!("Send review ({review_comments})"))
                    .on_press_maybe(
                        (!sending)
                            .then_some(Action::SendReview)
                            .and_then(|action| self.gated(context, action)),
                    )
                    .into(),
            );
        }
        footer.push(crate::interaction::tooltip(
            send,
            crate::interaction::RichTip::new("Send").shortcut(SEND_CHORD),
        ));
        let rows = vec![
            editor.into(),
            widget::row::with_children(footer)
                .spacing(space::S)
                .align_y(Alignment::Center)
                .wrap()
                .into(),
        ];
        // The menu opens above the composer, over the timeline, as the
        // conversation's own composer menu does, rather than over the text
        // being written.
        crate::interaction::composer_popover(
            widget::container(widget::column::with_children(rows).spacing(space::S))
                .padding(Padding::from([space::S, space::L]))
                .width(Length::Fill),
            menu,
            widget::Id::new(DESTINATION_CONTROL_ID),
            Action::DestinationMenu(false),
        )
    }

    fn destination_label(&self, candidate: &Candidate, destination: Destination) -> String {
        match destination {
            Destination::Author => super::super::author_name(candidate, &self.sessions)
                .unwrap_or_else(|| "The authoring agent".to_owned()),
            Destination::New(None) => "A new chat".to_owned(),
            Destination::New(Some(provider)) => format!("A new {} session", provider.label()),
        }
    }

    /// The destination as the object of a sentence: an agent's name as it
    /// is, the rest in lower case.
    fn destination_object(&self, candidate: &Candidate, destination: Destination) -> String {
        match destination {
            Destination::Author => super::super::author_name(candidate, &self.sessions)
                .unwrap_or_else(|| "the authoring agent".to_owned()),
            Destination::New(None) => "a new chat".to_owned(),
            Destination::New(Some(provider)) => format!("a new {} session", provider.label()),
        }
    }

    /// The control that names who feedback goes to, and its menu while open.
    fn destination_picker<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> (Element<'a, Action>, Option<Element<'a, Action>>) {
        let open = self.menu == Some(DESTINATION_CONTROL_ID);
        let destination = self.destination();
        let mut label = self.destination_label(candidate, destination);
        if matches!(destination, Destination::New(Some(provider)) if context.unusable.contains(&provider))
        {
            label.push_str(" · not ready to use");
        }
        let anchor = widget::button::custom(
            widget::row::with_children(vec![
                widget::icon(
                    match destination {
                        Destination::Author => Icon::Chat,
                        Destination::New(_) => Icon::Plus,
                    }
                    .handle(),
                )
                .size(design::COMPACT_ICON_SIZE)
                .into(),
                design::body(label)
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                widget::icon(Icon::ChevronDown.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            ])
            .spacing(space::XS)
            .align_y(Alignment::Center),
        )
        .name("Choose who the feedback goes to")
        .id(widget::Id::new(DESTINATION_CONTROL_ID))
        .class(crate::ui_controls::control_style(open, None))
        .padding([space::XS, space::S])
        .on_press_maybe(self.gated(context, Action::DestinationMenu(!open)));
        let content = (open && !context.modal_open).then(|| {
            let mut items: Vec<Element<'a, Action>> = Vec::new();
            let author_reason = match &candidate.author {
                None => Some("You filed this candidate; no agent did"),
                Some(_) if candidate.session_ended => Some("Its chat has ended"),
                Some(_) => None,
            };
            let author = popover_choice(
                Icon::Chat.handle(),
                self.destination_label(candidate, Destination::Author),
                author_reason.unwrap_or("The agent that filed it, in its own chat"),
                destination == Destination::Author,
                Action::Destination(Destination::Author),
            );
            items.push(if author_reason.is_some() {
                author.on_press_maybe(None).into()
            } else {
                author.into()
            });
            items.push(design::horizontal_rule());
            items.push(
                popover_choice(
                    Icon::Plus.handle(),
                    "A new chat",
                    "In its worktree and channel, with an agent chosen for you",
                    destination == Destination::New(None),
                    Action::Destination(Destination::New(None)),
                )
                .into(),
            );
            for provider in Provider::ALL {
                let chosen = destination == Destination::New(Some(provider));
                let unusable = context.unusable.contains(&provider);
                if unusable && !chosen {
                    continue;
                }
                items.push(owned(
                    provider as u8 as u64,
                    popover_choice(
                        crate::ui_controls::provider_icon(provider),
                        format!("A new {} session", provider.label()),
                        if unusable {
                            "Not ready to use; set it up in Settings"
                        } else {
                            ""
                        },
                        chosen,
                        Action::Destination(Destination::New(Some(provider))),
                    ),
                ));
            }
            pointer_moves_focus(widget::column::with_children(items).width(DESTINATION_WIDTH))
        });
        (anchor.into(), content)
    }

    /// The commits its base does not have, newest first.
    fn commits_view<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        if !context.local {
            return remote_note();
        }
        let commits = match &self.commits {
            Load::Idle | Load::Loading => return loading("Reading commits…"),
            Load::Failed(error) => {
                return placeholder("The commits couldn’t be read")
                    .icon(Icon::Warning.handle())
                    .detail(error.as_str())
                    .action(
                        crate::ui_controls::button::secondary("Try again")
                            .on_press_maybe(self.gated(context, Action::RetryRead)),
                    )
                    .into();
            }
            Load::Ready(log) => &log.commits,
        };
        if commits.is_empty() {
            return placeholder("No commits yet")
                .icon(Icon::Commit.handle())
                .detail(format!(
                    "{} has nothing {} does not.",
                    crate::work::branch_name(&candidate.branch).to_string_lossy(),
                    git::short_ref(&candidate.base_branch)
                ))
                .into();
        }
        let rows = commits
            .iter()
            .map(|commit| {
                widget::row::with_children(vec![
                    widget::icon(Icon::Commit.handle())
                        .size(design::ROW_ICON_SIZE)
                        .into(),
                    widget::column::with_children(vec![
                        crate::ui_controls::FadeText::heading(commit.subject.as_str())
                            .width(Length::Fill)
                            .into(),
                        muted(
                            match Some(commit.at_ms)
                                .filter(|at| *at != 0)
                                .and_then(crate::ui_controls::timestamp_ms)
                            {
                                Some(at) => format!(
                                    "{} · {}",
                                    commit.author,
                                    crate::ui_controls::Calendar::at_unix_ms(context.now_ms)
                                        .recent(at)
                                        .text
                                ),
                                None => commit.author.clone(),
                            },
                        )
                        .into(),
                    ])
                    .spacing(space::XXS)
                    .width(Length::Fill)
                    .into(),
                    design::caption(short(&commit.oid).to_owned())
                        .font(cosmic::iced::Font::MONOSPACE)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center)
                .into()
            })
            .collect::<Vec<Element<'a, Action>>>();
        let mut column = widget::column::with_children(rows).spacing(space::M);
        if commits.len() >= git::MAX_COMMITS {
            column = column.push(muted(format!(
                "Showing the newest {} commits.",
                git::MAX_COMMITS
            )));
        }
        crate::interaction::overflow_fade_y(
            widget::scrollable(
                widget::container(column).padding(design::with_vertical_rail(Padding::from([
                    space::M,
                    space::L,
                ]))),
            )
            .id(widget::Id::new(format!(
                "candidates.commits.{}",
                candidate.id
            )))
            .direction(iced::widget::scrollable::Direction::Vertical(
                design::scrollbar(),
            ))
            .width(Length::Fill)
            .height(Length::Fill),
            design::base,
        )
    }

    /// Every changed file's diff, with comments drafted on its lines.
    fn files_view<'a>(
        &'a self,
        candidate: &'a Candidate,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        if !context.local {
            return remote_note();
        }
        // Comments not sent list whether or not there are changes to show:
        // they can still be sent, changed or removed.
        let bare = self.lines.is_empty();
        match &self.comparison {
            Load::Idle | Load::Loading if bare => return loading("Reading changes…"),
            Load::Failed(error) if bare => {
                return placeholder("The changes couldn’t be read")
                    .icon(Icon::Warning.handle())
                    .detail(error.as_str())
                    .action(
                        crate::ui_controls::button::secondary("Try again")
                            .on_press_maybe(self.gated(context, Action::RetryRead)),
                    )
                    .into();
            }
            Load::Ready(comparison) if comparison.files.is_empty() && bare => {
                if let Some((first, rest)) = comparison.gaps.split_first() {
                    let mut said = placeholder(first.words()).icon(Icon::Warning.handle());
                    if let Some(second) = rest.first() {
                        said = said.detail(second.words());
                    }
                    return said.into();
                }
                if self.branch {
                    return placeholder(no_changes(candidate))
                        .icon(Icon::Diff.handle())
                        .into();
                }
                return placeholder("No changes yet")
                    .icon(Icon::Diff.handle())
                    .detail("The branch changes no files against its base.")
                    .into();
            }
            _ => {}
        }
        let mut summary: Vec<Element<'a, Action>> = match &self.comparison {
            Load::Idle | Load::Loading => vec![muted("Reading changes…").into()],
            Load::Failed(error) => vec![
                design::caption(format!(
                    "The changes couldn’t be read: {}",
                    design::failure_cause(error)
                ))
                .class(cosmic::theme::Text::Custom(design::warning_text))
                .into(),
                crate::ui_controls::button::secondary("Try again")
                    .on_press_maybe(self.gated(context, Action::RetryRead))
                    .into(),
            ],
            Load::Ready(comparison) if comparison.files.is_empty() => {
                vec![
                    muted(if self.changes_wait() {
                        "Newer changes show once you finish this comment"
                    } else {
                        "No changes yet"
                    })
                    .into(),
                ]
            }
            Load::Ready(comparison) => {
                let (added, removed) = (0..comparison.files.len())
                    .filter_map(|file| self.line_counts(file))
                    .fold((0, 0), |(added, removed), (more, less)| {
                        (added + more, removed + less)
                    });
                let mut summary = vec![
                    design::caption(crate::candidates_ui::files(
                        (comparison.files.len() + comparison.omitted) as u64,
                    ))
                    .into(),
                    crate::ui_controls::change_counts(&format!("+{added} −{removed}")),
                ];
                if !self.branch {
                    summary.push(
                        muted(if self.changes_wait() {
                            "Newer changes show once you finish this comment"
                        } else {
                            "Select a line to comment on it"
                        })
                        .into(),
                    );
                } else if !comparison.uncommitted.is_empty() {
                    let uncommitted = comparison.uncommitted.len() as u64;
                    summary
                        .push(muted(crate::ui_controls::uncommitted_label(uncommitted, "")).into());
                }
                summary
            }
        };
        summary.push(widget::Space::new().width(Length::Fill).into());
        if self.rendering {
            summary.push(crate::ui_controls::activity_spinner(
                12.0,
                design::muted_color,
            ));
        }
        let review_comments = self.review_comment_count();
        if review_comments > 0 {
            summary.push(
                crate::ui_controls::button::primary(format!(
                    "Send review ({review_comments}) to {}",
                    self.destination_object(candidate, self.destination())
                ))
                .on_press_maybe(
                    self.sending
                        .is_none()
                        .then_some(Action::SendReview)
                        .and_then(|action| self.gated(context, action)),
                )
                .into(),
            );
        }
        let summary = widget::row::with_children(summary)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .wrap();
        let gaps = self.comparison.ready().into_iter().flat_map(|comparison| {
            comparison.gaps.iter().map(|gap| {
                design::caption(gap.words())
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .into()
            })
        });
        let summary = widget::container(
            widget::column::with_children(std::iter::once(summary.into()).chain(gaps))
                .spacing(space::XS),
        )
        .padding(Padding::from([space::S, space::L]));
        let keys = self.lines.iter().map(|line| line.key()).collect();
        let palette = DiffPalette::new(&cosmic::theme::active());
        let lines = &self.lines;
        let editing_key = self.editing.as_ref().map(|_| Line::Editor.key());
        let list = crate::ui_controls::culled_column(keys, move |index| {
            self.line(lines[index], &palette, context)
        })
        .estimate(DIFF_LINE)
        .keep_built(editing_key);
        let mut body = widget::column::with_children(vec![list.into()]);
        if let Some(comparison) = self.comparison.ready()
            && comparison.omitted > 0
        {
            body = body.push(
                widget::container(muted(format!(
                    "{} more not shown.",
                    crate::candidates_ui::files(comparison.omitted as u64)
                )))
                .padding(space::S),
            );
        }
        widget::column::with_children(vec![
            summary.into(),
            design::horizontal_rule(),
            crate::interaction::overflow_fade_y(
                widget::scrollable(widget::container(body).padding(design::with_vertical_rail(
                    Padding::from([space::S, space::L]),
                )))
                .id(self.control(FILES_ID))
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
                design::base,
            ),
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn line<'a>(
        &'a self,
        line: Line,
        palette: &DiffPalette,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let skipped = || widget::Space::new().height(0).into();
        match line {
            Line::File(file) => {
                let Some(entry) = self
                    .comparison
                    .ready()
                    .and_then(|comparison| comparison.files.get(file))
                else {
                    return skipped();
                };
                let collapsed = self.collapsed.contains(&file);
                let path = entry.path.display();
                let name = match &entry.old_path {
                    Some(old) if entry.kind == ChangeKind::Renamed => {
                        format!("{} → {path}", old.display())
                    }
                    _ => path.into_owned(),
                };
                let mut parts: Vec<Element<'a, Action>> = vec![
                    widget::icon(
                        if collapsed {
                            Icon::ChevronRight
                        } else {
                            Icon::ChevronDown
                        }
                        .handle(),
                    )
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                    crate::ui_controls::FadeText::caption(name.clone())
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .width(Length::Fill)
                        .into(),
                ];
                if let Some((added, removed)) = self.line_counts(file) {
                    parts.push(crate::ui_controls::change_counts(&format!(
                        "+{added} −{removed}"
                    )));
                }
                let kind = match entry.kind {
                    ChangeKind::Added | ChangeKind::Untracked => Some("Added"),
                    ChangeKind::Deleted => Some("Deleted"),
                    ChangeKind::Renamed => Some("Renamed"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    parts.push(muted(kind).into());
                }
                let uncommitted = self.uncommitted(file);
                if let Some(uncommitted) = uncommitted {
                    parts.push(muted(uncommitted).into());
                }
                widget::container(
                    widget::button::custom(
                        widget::row::with_children(parts)
                            .spacing(space::S)
                            .align_y(Alignment::Center),
                    )
                    .name(format!(
                        "{} {name}{}",
                        if collapsed { "Expand" } else { "Collapse" },
                        uncommitted.map_or_else(String::new, |uncommitted| {
                            format!(", {}", uncommitted.to_lowercase())
                        })
                    ))
                    .class(crate::work_ui::card_style(false))
                    .padding([space::XS, space::S])
                    .width(Length::Fill)
                    .on_press_maybe(self.gated(context, Action::ToggleFile(file))),
                )
                .padding(Padding {
                    top: if file == 0 { 0.0 } else { space::M },
                    ..Padding::ZERO
                })
                .into()
            }
            Line::Note(file) => {
                let note = match self.diffs.get(&file).map(Arc::as_ref) {
                    None => "Reading…".to_owned(),
                    Some(RenderedDiff::NoText(_)) => {
                        "This file’s change can’t be shown as text: it is binary, too large, or not a regular file.".to_owned()
                    }
                    Some(RenderedDiff::Error(error)) => format!("Couldn’t read this file’s change: {error}"),
                    Some(RenderedDiff::Text { .. }) => return skipped(),
                };
                widget::container(muted(note)).padding(space::S).into()
            }
            Line::Row { file, row } => {
                let Some(RenderedDiff::Text { model, .. }) = self.diffs.get(&file).map(Arc::as_ref)
                else {
                    return skipped();
                };
                let Some(diff_row) = model.inline_rows.get(row) else {
                    return skipped();
                };
                self.diff_row(file, model, diff_row, palette, context)
            }
            Line::Fold { file, run, hidden } => widget::button::custom(
                widget::container(muted(match hidden {
                    1 => "Show 1 unchanged line".to_owned(),
                    hidden => format!("Show {hidden} unchanged lines"),
                }))
                .padding(Padding::from([space::XXS, GUTTER * 2.0 + space::S])),
            )
            .class(cosmic::theme::Button::Text)
            .padding(0)
            .width(Length::Fill)
            .on_press_maybe(self.gated(context, Action::Unfold(file, run)))
            .into(),
            Line::Draft(index) => {
                let Some(draft) = self.drafts.get(index) else {
                    return skipped();
                };
                widget::container(
                    widget::container(
                        widget::column::with_children(vec![
                            widget::row::with_children(vec![
                                badge("Pending", Tone::Themed(design::accent_color)),
                                muted(format!("{}:{}", draft.file.display(), draft.line))
                                    .width(Length::Fill)
                                    .into(),
                                icon_button(Icon::Edit, "Edit draft comment")
                                    .compact()
                                    .on_press_maybe(self.gated(context, Action::EditDraft(index)))
                                    .into(),
                                icon_button(Icon::Delete, "Remove draft comment")
                                    .compact()
                                    .on_press_maybe(self.gated(context, Action::RemoveDraft(index)))
                                    .into(),
                            ])
                            .spacing(space::XS)
                            .align_y(Alignment::Center)
                            .into(),
                            design::body(draft.text.as_str()).into(),
                        ])
                        .spacing(space::XS),
                    )
                    .padding(space::S)
                    .width(Length::Fill)
                    .class(design::surface(
                        Some(design::raised),
                        [design::RADIUS_S; 4],
                        true,
                    )),
                )
                .padding(Padding::from([space::XS, space::S]))
                .into()
            }
            Line::Editor => {
                let Some(editing) = &self.editing else {
                    return skipped();
                };
                let selected = editing.content.selection_span().selection.is_some();
                let editor = crate::ui_controls::field::TextEditor::new(
                    format!("Comment on line {}", editing.line),
                    &editing.content,
                )
                .id(widget::Id::new(DRAFT_ID))
                .placeholder("Comment on this line")
                .padding(space::S)
                .height(Length::Fixed(72.0))
                .key_binding(move |press| {
                    draft_key_binding_for(press, selected, cfg!(target_os = "macos"))
                })
                .on_action(Action::Draft);
                widget::container(
                    widget::column::with_children(vec![
                        muted(format!("{}:{}", editing.file.display(), editing.line)).into(),
                        editor.into(),
                        widget::row::with_children(vec![
                            muted("Comments are sent together as one review.")
                                .width(Length::Fill)
                                .into(),
                            crate::ui_controls::button::secondary("Cancel")
                                .on_press_maybe(self.gated(context, Action::CancelDraft))
                                .into(),
                            crate::interaction::tooltip(
                                crate::ui_controls::button::primary(
                                    if editing.replaces.is_some() {
                                        "Save comment"
                                    } else {
                                        "Add to review"
                                    },
                                )
                                .on_press_maybe(self.gated(context, Action::SaveDraft)),
                                SEND_CHORD,
                            ),
                        ])
                        .spacing(space::S)
                        .align_y(Alignment::Center)
                        .into(),
                    ])
                    .spacing(space::S),
                )
                .padding(Padding::from([space::XS, space::S]))
                .into()
            }
        }
    }

    /// That a file's change isn't committed, and what sets it apart from
    /// another of the same file.
    fn uncommitted(&self, file: usize) -> Option<&'static str> {
        let uncommitted = self.comparison.ready()?.uncommitted(file)?;
        Some(match uncommitted.area {
            ChangeArea::Staged => "Uncommitted, staged",
            ChangeArea::Conflict => "Uncommitted, in conflict",
            ChangeArea::Unstaged | ChangeArea::Untracked => "Uncommitted",
        })
    }

    /// One row of a file's diff: its line numbers and text, pressed to
    /// comment on its new line.
    fn diff_row<'a>(
        &'a self,
        file: usize,
        model: &'a crate::diff_view::DiffModel,
        row: &'a crate::diff_view::InlineDiffRow,
        palette: &DiffPalette,
        context: Context<'a>,
    ) -> Element<'a, Action> {
        let old = row.kind == DiffRowKind::Deletion;
        let syntax = model.syntax.line(
            old,
            if old { row.old_line } else { row.new_line },
            palette.dark,
        );
        let spans = styled_line_spans::<()>(
            model.inline_text(row),
            &row.changed,
            syntax,
            row.kind,
            palette,
            Some(cosmic::iced::Font::MONOSPACE.family),
        );
        let number = |line: Option<u32>| -> Element<'a, Action> {
            widget::container(
                iced::widget::text(line.map(|line| line.to_string()).unwrap_or_default())
                    .size(DIFF_FONT)
                    .font(cosmic::iced::Font::MONOSPACE)
                    .class(cosmic::theme::Text::Custom(
                        crate::diff_view::diff_gutter_text,
                    )),
            )
            .width(Length::Fixed(GUTTER))
            .align_x(iced::alignment::Horizontal::Right)
            .padding(Padding {
                right: space::XS,
                ..Padding::ZERO
            })
            .into()
        };
        let sign = match row.kind {
            DiffRowKind::Addition => "+",
            DiffRowKind::Deletion => "−",
            _ => " ",
        };
        let background = palette.row_background(row.kind);
        let content = widget::container(
            widget::row::with_children(vec![
                number(row.old_line),
                number(row.new_line),
                iced::widget::text(sign)
                    .size(DIFF_FONT)
                    .font(cosmic::iced::Font::MONOSPACE)
                    .width(Length::Fixed(14.0))
                    .into(),
                iced::widget::rich_text(spans)
                    .size(DIFF_FONT)
                    .font(cosmic::iced::Font::MONOSPACE)
                    .line_height(iced::widget::text::LineHeight::Absolute(iced::Pixels(
                        DIFF_LINE,
                    )))
                    .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                    .width(Length::Fill)
                    .into(),
            ])
            .align_y(Alignment::Start),
        )
        .style(move |_| widget::container::Style {
            background: Some(iced::Background::Color(background)),
            ..Default::default()
        })
        .width(Length::Fill);
        match row.new_line {
            // Nobody takes comments on a branch nothing was filed from.
            Some(line) if !old && !context.modal_open && !self.branch => {
                widget::mouse_area(content)
                    .interaction(iced::mouse::Interaction::Pointer)
                    .on_press(Action::Comment(file, line))
                    .into()
            }
            _ => content.into(),
        }
    }
}

/// One entry of a candidate's timeline.
#[derive(Clone, Copy)]
enum Entry<'a> {
    Description,
    Earlier,
    Event(&'a Event),
}

fn loading<'a>(label: &'a str) -> Element<'a, Action> {
    widget::container(
        widget::row::with_children(vec![
            crate::ui_controls::activity_spinner(14.0, design::muted_color),
            muted(label).into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .center(Length::Fill)
    .into()
}

fn remote_note<'a>() -> Element<'a, Action> {
    placeholder("Not available for another device’s projects")
        .icon(Icon::Diff.handle())
        .into()
}

fn rfc3339(ms: u64) -> String {
    i64::try_from(ms)
        .ok()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
        .map(|at| at.to_string())
        .unwrap_or_default()
}

/// `#123` for a GitHub pull request link, else the link.
fn pull_request_label(url: &str) -> String {
    url.rsplit_once("/pull/")
        .and_then(|(_, number)| number.split(['/', '#', '?']).next())
        .filter(|number| number.chars().all(|ch| ch.is_ascii_digit()) && !number.is_empty())
        .map_or_else(|| url.to_owned(), |number| format!("#{number}"))
}

fn composer_key_binding_for(
    press: text_editor::KeyPress,
    selected: bool,
    macos: bool,
) -> Option<text_editor::Binding<Action>> {
    if matches!(
        press.key,
        iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter)
    ) && press.modifiers.command()
        && !press.modifiers.shift()
        && !press.modifiers.alt()
    {
        return Some(text_editor::Binding::Custom(Action::Send));
    }
    if matches!(
        press.key,
        iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
    ) {
        return Some(text_editor::Binding::Unfocus);
    }
    crate::text_selection::deletion_for(&press, selected, macos)
        .or_else(|| text_editor::Binding::from_key_press(press))
}

fn draft_key_binding_for(
    press: text_editor::KeyPress,
    selected: bool,
    macos: bool,
) -> Option<text_editor::Binding<Action>> {
    if matches!(
        press.key,
        iced::keyboard::Key::Named(iced::keyboard::key::Named::Enter)
    ) && press.modifiers.command()
    {
        return Some(text_editor::Binding::Custom(Action::SaveDraft));
    }
    if matches!(
        press.key,
        iced::keyboard::Key::Named(iced::keyboard::key::Named::Escape)
    ) {
        return Some(text_editor::Binding::Custom(Action::CloseDraft));
    }
    crate::text_selection::deletion_for(&press, selected, macos)
        .or_else(|| text_editor::Binding::from_key_press(press))
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::keyboard::{Key, Modifiers, key::Named};

    fn focused(named: Named, modifiers: Modifiers) -> text_editor::KeyPress {
        text_editor::KeyPress {
            key: Key::Named(named),
            modified_key: Key::Named(named),
            physical_key: iced::keyboard::key::Physical::Unidentified(
                iced::keyboard::key::NativeCode::Unidentified,
            ),
            modifiers,
            text: None,
            status: text_editor::Status::Focused { is_hovered: false },
            repeat: false,
            composing: false,
        }
    }

    #[test]
    fn candidates_feedback_and_draft_editors_wire_platform_deletions() {
        for binding in [
            composer_key_binding_for(focused(Named::Backspace, Modifiers::ALT), false, true),
            draft_key_binding_for(focused(Named::Backspace, Modifiers::ALT), false, true),
        ] {
            assert!(matches!(
                binding,
                Some(text_editor::Binding::Sequence(steps))
                    if matches!(
                        steps.as_slice(),
                        [
                            text_editor::Binding::Select(text_editor::Motion::WordLeft),
                            text_editor::Binding::Backspace
                        ]
                    )
            ));
        }

        for binding in [
            composer_key_binding_for(focused(Named::Backspace, Modifiers::LOGO), false, true),
            draft_key_binding_for(focused(Named::Backspace, Modifiers::LOGO), false, true),
        ] {
            assert!(matches!(
                binding,
                Some(text_editor::Binding::Sequence(steps))
                    if matches!(
                        steps.as_slice(),
                        [
                            text_editor::Binding::Select(text_editor::Motion::Home),
                            text_editor::Binding::Backspace
                        ]
                    )
            ));
        }

        for binding in [
            composer_key_binding_for(focused(Named::Delete, Modifiers::LOGO), false, true),
            draft_key_binding_for(focused(Named::Delete, Modifiers::LOGO), false, true),
        ] {
            assert!(matches!(
                binding,
                Some(text_editor::Binding::Sequence(steps))
                    if matches!(
                        steps.as_slice(),
                        [
                            text_editor::Binding::Select(text_editor::Motion::End),
                            text_editor::Binding::Delete
                        ]
                    )
            ));
        }

        assert!(matches!(
            composer_key_binding_for(focused(Named::Backspace, Modifiers::ALT), true, true),
            Some(text_editor::Binding::Backspace)
        ));
        assert!(matches!(
            draft_key_binding_for(focused(Named::Backspace, Modifiers::CTRL), false, false),
            Some(text_editor::Binding::Sequence(steps))
                if matches!(
                    steps.as_slice(),
                    [
                        text_editor::Binding::Select(text_editor::Motion::WordLeft),
                        text_editor::Binding::Backspace
                    ]
                )
        ));
        assert!(matches!(
            composer_key_binding_for(
                focused(Named::Enter, Modifiers::COMMAND),
                false,
                cfg!(target_os = "macos")
            ),
            Some(text_editor::Binding::Custom(Action::Send))
        ));
        assert!(matches!(
            draft_key_binding_for(
                focused(Named::Enter, Modifiers::COMMAND),
                false,
                cfg!(target_os = "macos")
            ),
            Some(text_editor::Binding::Custom(Action::SaveDraft))
        ));
        assert!(matches!(
            draft_key_binding_for(focused(Named::Escape, Modifiers::empty()), false, true),
            Some(text_editor::Binding::Custom(Action::CloseDraft))
        ));
    }
}
