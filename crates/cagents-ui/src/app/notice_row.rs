//! What the person asked for and its answer, told as it happens in the status
//! bar's own row: what didn't happen, or that it did, with the way on.
//!
//! The row is always there, so nothing the person is reading, typing or about
//! to press moves when it speaks. It says one thing at a time, the newest,
//! joins what failed for one reason, and counts the rest, all of which stand
//! in Notices. A failure stays until it is dealt with or put away. With the
//! status bar hidden the same words come on a card over the sidebar, again
//! moving nothing.
use super::*;
use crate::model::TerminalId;
use std::collections::HashSet;

/// The narrowest window whose status bar holds an answer beside the usage
/// figures. Below it they make way while the answer stands.
const ROOM_FOR_FIGURES: f32 = 1_200.0;
/// The control size of the status bar's row.
const CONTROL_HEIGHT: f32 = 20.0;
/// The most actions an answer offers in the row; Notices has them all.
const ROW_ACTIONS: usize = 2;
/// How many of the things one cause stopped a notice names.
const JOINED_LINES: usize = 6;
/// The card's width while the sidebar is too narrow to hold it.
const CARD_WIDTH: f32 = 320.0;

/// Something a notice offers to do about what it says.
#[derive(Debug, Clone)]
pub(super) struct NoticeAction {
    pub(super) label: Cow<'static, str>,
    /// What pressing it does, for someone who hears it apart from the notice.
    pub(super) name: Cow<'static, str>,
    /// Its focus identity in Notices.
    pub(super) id: String,
    pub(super) message: Message,
}

impl NoticeAction {
    pub(super) fn new(
        label: impl Into<Cow<'static, str>>,
        name: impl Into<Cow<'static, str>>,
        id: impl Into<String>,
        message: Message,
    ) -> Self {
        Self {
            label: label.into(),
            name: name.into(),
            id: id.into(),
            message,
        }
    }

    pub(super) fn view<'a>(self) -> Element<'a, Message> {
        notice_surface_action(
            self.label,
            self.name,
            widget::Id::new(self.id),
            self.message,
        )
    }

    pub(super) fn quiet_view<'a>(self) -> Element<'a, Message> {
        notice_surface_quiet_action(
            self.label,
            self.name,
            widget::Id::new(self.id),
            self.message,
        )
    }
}

/// A notice that stands outside the log, with what it offers.
pub(super) struct NoticeContent<'a> {
    pub(super) severity: NoticeSeverity,
    pub(super) message: String,
    /// A lesser line under it: why an action is missing, or what goes on.
    pub(super) note: Option<Cow<'a, str>>,
    pub(super) details: Option<Cow<'a, str>>,
    pub(super) actions: Vec<NoticeAction>,
    pub(super) dismiss: Option<NoticeAction>,
}

impl<'a> NoticeContent<'a> {
    /// Its controls, in the order Tab takes them, `source` naming the notice
    /// and `details_open` what the control for its details does, if it has one.
    pub(super) fn focus_ids(
        self,
        source: Source,
        details_open: Option<bool>,
    ) -> impl Iterator<Item = String> {
        self.dismiss
            .into_iter()
            .map(|action| action.id)
            .chain(details_open.map(|_| notice_details::control_id(source)))
            .chain(self.actions.into_iter().map(|action| action.id))
    }

    /// The notice as Notices lists it.
    pub(super) fn view(self, source: Source, details_open: Option<bool>) -> Element<'a, Message> {
        let mut lines = vec![notice_body(self.message)];
        lines.extend(self.note.map(notice_detail));
        if let Some(details) = self.details {
            lines.extend(notice_details::view(source, details, details_open));
        }
        lines.extend(actions_view(self.actions));
        notice_surface(
            self.severity,
            widget::column::with_children(lines)
                .spacing(space::XS)
                .width(Length::Fill)
                .into(),
            self.dismiss.map(NoticeAction::quiet_view),
        )
    }
}

/// A notice's actions beneath its words, wrapped rather than squeezed.
pub(super) fn actions_view<'a>(actions: Vec<NoticeAction>) -> Option<Element<'a, Message>> {
    (!actions.is_empty()).then(|| {
        widget::flex_row(actions.into_iter().map(NoticeAction::view).collect())
            .spacing(space::XS as u16)
            .into()
    })
}

/// What Notices lists from the log.
pub(super) enum Listed<'a> {
    One(&'a LoggedNotice),
    /// Several that failed for one reason, newest first.
    Joined(Vec<&'a LoggedNotice>),
}

impl Listed<'_> {
    pub(super) fn can_be_dismissed(&self) -> bool {
        match self {
            Self::One(entry) => entry.notice.can_be_dismissed(),
            // They failed.
            Self::Joined(_) => true,
        }
    }
}

/// Whose words the row has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Logged(u64),
    /// How the stop of a closed chat went, which stands with the chat rather
    /// than in the log.
    Stop(TerminalId),
}

/// The stop of a chat the person closed, as they were last told of it.
#[derive(Debug)]
struct ToldStop {
    id: TerminalId,
    severity: NoticeSeverity,
    at: Instant,
    put_away: bool,
}

#[derive(Debug, Default)]
pub(super) struct State {
    /// The pointer or the keyboard is on the answer: it stays, and nothing
    /// newer takes its place.
    attended: bool,
    held: Option<Source>,
    /// The stops asked for in this window's run. One a former run left is in
    /// Notices alone.
    asked_stops: HashSet<TerminalId>,
    stops: Vec<ToldStop>,
}

impl State {
    pub(super) fn is_attended(&self) -> bool {
        self.attended
    }

    pub(super) fn has_stops(&self) -> bool {
        !self.stops.is_empty()
    }

    /// The person asked for the conversation `id` to stop, so how that goes
    /// is theirs to hear.
    pub(super) fn ask_stop(&mut self, id: TerminalId) {
        self.asked_stops.insert(id);
        self.stops.retain(|stop| stop.id != id);
    }

    /// Follows the stops standing now: one that settled leaves, and one that
    /// went another way is told afresh.
    fn follow_stops(&mut self, standing: &[(TerminalId, NoticeSeverity)], now: Instant) {
        if self.stops.is_empty() && standing.is_empty() {
            return;
        }
        self.stops
            .retain(|stop| standing.contains(&(stop.id, stop.severity)));
        for &(id, severity) in standing {
            if self.asked_stops.contains(&id) && !self.stops.iter().any(|stop| stop.id == id) {
                self.stops.push(ToldStop {
                    id,
                    severity,
                    at: now,
                    put_away: false,
                });
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    /// The pointer or the keyboard came to the answer, or both have gone.
    Attended(bool),
    /// Take the answer out of the row. It stays in Notices.
    PutAway(Source),
    /// Dismiss everything in Notices that failed for this one's reason.
    DismissAlike(u64),
    /// Show the whole of a notice's details in Notices, or cut them again.
    ToggleDetails(Source),
    /// Go to the pane a notice is about.
    OpenPane(CardId),
    /// Reopen the closed chat a notice says kept its unsent message.
    ReopenKept(CardId),
    /// Bring back the deleted channel a notice names.
    UndoChannelDeletion(crate::model::ChannelId),
    /// Go to the page of Settings a notice speaks of.
    OpenSettings(SettingsCategory),
    /// Open the page of the bot a notice is about.
    OpenBotPage(uuid::Uuid),
}

/// What the row says.
struct Answer<'a> {
    source: Source,
    severity: NoticeSeverity,
    message: Cow<'a, str>,
    actions: Vec<NoticeAction>,
    /// Whether Notices says more of it than the row does.
    detailed: bool,
    /// How many other answers wait in Notices.
    more: usize,
}

/// What the row says of a failure that `others` share the cause of: its own
/// words, since the rest are named only in Notices.
fn with_others(message: &str, others: usize) -> String {
    let message = message.trim_end();
    let stop = if message.ends_with(['.', '!', '?', '…']) {
        ""
    } else {
        "."
    };
    let others = match others {
        1 => "1 other".to_owned(),
        others => format!("{others} others"),
    };
    format!("{message}{stop} {others} failed for the same reason.")
}

/// What `count` things that failed together, `first` among them, come to.
pub(super) fn joined_message(first: &LoggedNotice, count: usize) -> String {
    if first.unanswered {
        format!("Cagents' background service stopped responding, so {count} things didn't happen.")
    } else {
        format!("{count} things didn't happen, for the same reason.")
    }
}

impl Cagents {
    /// The answers standing, newest first, except that work under way comes
    /// after them all while any of them is a failure: it goes on for as long as
    /// it takes, and would hide the failure for all of it.
    fn standing_answers(&self) -> Vec<Source> {
        let mut answers: Vec<_> = self
            .notices
            .answers()
            .map(|entry| {
                (
                    Source::Logged(entry.id),
                    entry.notice.severity,
                    entry.raised_at,
                )
            })
            .chain(
                self.notice_row
                    .stops
                    .iter()
                    .filter(|stop| !stop.put_away)
                    .map(|stop| (Source::Stop(stop.id), stop.severity, stop.at)),
            )
            .collect();
        let failing = answers.iter().any(|(_, severity, _)| severity.is_failure());
        // Stable, so notices of one instant keep the log's own order.
        answers.sort_by_key(|(_, severity, at)| {
            (
                failing && *severity == NoticeSeverity::Progress,
                std::cmp::Reverse(*at),
            )
        });
        answers.into_iter().map(|(source, ..)| source).collect()
    }

    /// Settles what the row says once an update is done: a chat's stop that
    /// went another way, and what the person is on, which nothing replaces.
    pub(super) fn settle_notice_row(&mut self) {
        let stops = self.standing_stops();
        self.notice_row.follow_stops(&stops, Instant::now());
        if !self.notice_row.attended {
            self.notice_row.held = None;
            return;
        }
        let answers = self.standing_answers();
        let holds = |held| answers.contains(&held);
        if !self.notice_row.held.is_some_and(holds) {
            self.notice_row.held = answers.first().copied();
        }
    }

    /// Gives the pane in front the keyboard once the control that had it is
    /// gone from the row.
    pub(super) fn keyboard_after_answer(&self) -> Task<Message> {
        match self.workspace.focused() {
            Some(card) if self.card_holds_keyboard(card) => {
                self.focus_unless_held_outside(self.card_keyboard_focus(card), None, None)
            }
            _ => Task::none(),
        }
    }

    pub(super) fn update_notice_row(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Attended(attended) => self.notice_row.attended = attended,
            Action::PutAway(source) => {
                let mut recorded = Task::none();
                match source {
                    Source::Logged(id) => {
                        recorded = Task::batch([
                            self.put_update_failure_aside(Some(id)),
                            self.put_update_news_aside(Some(id)),
                        ]);
                        self.notices.put_away(id);
                    }
                    Source::Stop(id) => self
                        .notice_row
                        .stops
                        .iter_mut()
                        .filter(|stop| stop.id == id)
                        .for_each(|stop| stop.put_away = true),
                }
                // The next one, if any, has its own control in the same
                // place, for the pointer and the keyboard alike.
                if self.standing_answers().is_empty() {
                    return Task::batch([recorded, self.keyboard_after_answer()]);
                }
                return recorded;
            }
            Action::ToggleDetails(source) => return self.toggle_notice_details(source),
            Action::OpenPane(card) => {
                if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
                    self.chrome_ui.close();
                }
                return self.focus_attention_card(card);
            }
            Action::ReopenKept(card) => {
                if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
                    self.chrome_ui.close();
                }
                return self.reopen_closed_pane(card);
            }
            Action::UndoChannelDeletion(channel) => {
                if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
                    self.chrome_ui.close();
                }
                return self.undo_channel_deletion(channel);
            }
            Action::OpenBotPage(bot) => {
                if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
                    self.chrome_ui.close();
                }
                self.resolve_notice(NoticeKey::BotRunMissed(bot));
                return self.open_automation(bot);
            }
            Action::OpenSettings(page) => {
                if self.chrome_ui.open_popup() == Some(chrome_ui::Popup::Notices) {
                    self.chrome_ui.close();
                }
                return self.dispatch(Message::Palette(palette_ui::Action::OpenSettingsPage(page)));
            }
            Action::DismissAlike(id) => {
                // Exactly those listed as one with it.
                let alike: Vec<_> = self
                    .listed_notices()
                    .into_iter()
                    .find_map(|listed| match listed {
                        Listed::Joined(joined) => joined
                            .iter()
                            .any(|entry| entry.id == id)
                            .then(|| joined.iter().map(|entry| entry.id).collect()),
                        Listed::One(_) => None,
                    })
                    .unwrap_or_else(|| vec![id]);
                for id in alike {
                    self.notices.dismiss(id);
                }
                return Task::batch([self.reconcile_notice_popup(), self.refocus_notices()]);
            }
        }
        Task::none()
    }

    /// The notices that say no more than that they failed for `shown`'s
    /// reason, `shown` among them, newest first. One with something to press,
    /// or that is tied to a record elsewhere, speaks for itself.
    pub(super) fn joined_notices(&self, shown: &LoggedNotice) -> Vec<&LoggedNotice> {
        let plain = |entry: &LoggedNotice| {
            entry.notice.daemon_notice_id.is_none()
                && !matches!(
                    entry.notice.key,
                    Some(
                        NoticeKey::TerminalSave(..)
                            | NoticeKey::UpdateVerification(_)
                            | NoticeKey::MergedWorktree(_)
                            | NoticeKey::DiskNearlyFull
                    )
                )
                && self.logged_actions(entry).is_empty()
        };
        if !plain(shown) {
            return Vec::new();
        }
        self.notices
            .recent()
            .filter(|entry| entry.shares_cause(shown) && plain(entry))
            .collect()
    }

    /// The log as Notices lists it, newest first, without what stands there
    /// in a notice of its own.
    pub(super) fn listed_notices(&self) -> Vec<Listed<'_>> {
        let mut joined_ids = HashSet::new();
        let mut listed = Vec::new();
        for entry in self.notices.recent() {
            if matches!(entry.notice.key, Some(NoticeKey::TerminalSave(..)))
                || joined_ids.contains(&entry.id)
            {
                continue;
            }
            // Two can each be near a third in time and not near each other,
            // so one already listed isn't listed again with a later group.
            let mut joined = self.joined_notices(entry);
            joined.retain(|entry| !joined_ids.contains(&entry.id));
            listed.push(if joined.len() > 1 {
                joined_ids.extend(joined.iter().map(|entry| entry.id));
                Listed::Joined(joined)
            } else {
                Listed::One(entry)
            });
        }
        listed
    }

    /// Several notices of one cause, in Notices, as one.
    pub(super) fn joined_notices_view<'a>(
        &self,
        joined: &[&'a LoggedNotice],
    ) -> Element<'a, Message> {
        let first = joined[0];
        let mut lines = vec![notice_body(joined_message(first, joined.len()))];
        lines.extend(
            joined
                .iter()
                .take(JOINED_LINES)
                .map(|entry| notice_detail(entry.notice.message.as_str())),
        );
        if joined.len() > JOINED_LINES {
            lines.push(notice_detail(format!(
                "and {} more",
                joined.len() - JOINED_LINES
            )));
        }
        if let Some(details) = &first.notice.details {
            let source = Source::Logged(first.id);
            lines.extend(notice_details::view(
                source,
                details.as_str(),
                self.chrome_ui.notice_details.open(source),
            ));
        }
        let severity = joined
            .iter()
            .map(|entry| entry.notice.severity)
            .max()
            .unwrap_or(first.notice.severity);
        notice_surface(
            severity,
            widget::column::with_children(lines)
                .spacing(space::XS)
                .width(Length::Fill)
                .into(),
            Some(
                NoticeAction::new(
                    "Dismiss",
                    format!("Dismiss these {} notices", joined.len()),
                    chrome_ui::notice_dismiss_id(first.id),
                    Message::NoticeRow(Action::DismissAlike(first.id)),
                )
                .quiet_view(),
            ),
        )
    }

    /// The way to the pane the notice under `key` is about, while it is open
    /// and isn't the one in front.
    pub(super) fn open_pane_action(&self, key: &NoticeKey, id: String) -> Option<NoticeAction> {
        let card = key.pane()?;
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open() && !self.closes_out_of_sight(card))
            .filter(|_| self.workspace.focused() != Some(card))?;
        let label = match state.kind {
            CardKind::Chat(_) => "Open chat",
            CardKind::Terminal(_) => "Open terminal",
            _ => "Open pane",
        };
        let name = match self.notice_pane_name(card) {
            Some(name) => Cow::Owned(format!("{label} {name}")),
            None => Cow::Borrowed(label),
        };
        Some(NoticeAction::new(
            label,
            name,
            id,
            Message::NoticeRow(Action::OpenPane(card)),
        ))
    }

    /// What the logged notice `entry` offers where it stands by itself: what
    /// can be done about it, then the way to its pane. A joined notice is
    /// about several, so it offers neither.
    pub(super) fn entry_actions(&self, entry: &LoggedNotice) -> Vec<NoticeAction> {
        let mut actions = self.logged_actions(entry);
        actions.extend(
            entry.notice.key.as_ref().and_then(|key| {
                self.open_pane_action(key, chrome_ui::notice_open_pane_id(entry.id))
            }),
        );
        actions
    }

    /// What can be done about what the logged notice `entry` says.
    pub(super) fn logged_actions(&self, entry: &LoggedNotice) -> Vec<NoticeAction> {
        if entry.worktree_close_retry().is_some() {
            return vec![NoticeAction::new(
                "Close it there too",
                "Retry closing this pane in other windows",
                chrome_ui::notice_retry_close_id(entry.id),
                Message::RetrySharedWorktreeClose(entry.id),
            )];
        }
        match &entry.notice.key {
            Some(NoticeKey::DeviceCopy(copy)) => self
                .device_copy_choices(*copy)
                .into_iter()
                .map(|(label, name, message, choice)| {
                    NoticeAction::new(
                        label,
                        name,
                        chrome_ui::notice_device_copy_id(entry.id, choice),
                        message,
                    )
                })
                .collect(),
            Some(NoticeKey::PaneMoved) => self.moved_pane_action().into_iter().collect(),
            Some(NoticeKey::KeptDraft(card)) if self.kept_chat_entry(*card).is_some() => {
                vec![NoticeAction::new(
                    "Reopen",
                    "Reopen the chat with its unsent message",
                    chrome_ui::notice_reopen_id(entry.id),
                    Message::NoticeRow(Action::ReopenKept(*card)),
                )]
            }
            Some(NoticeKey::ChannelDeleted(channel)) => self
                .channel_undo_action(*channel, chrome_ui::notice_undo_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::HeldPress(id)) => self
                .held_press_action(*id, chrome_ui::notice_call_off_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::BotRunMissed(bot)) => vec![NoticeAction::new(
                "See why",
                "Open the bot's page, which says why the run never began",
                chrome_ui::notice_why_missed_id(entry.id),
                Message::NoticeRow(Action::OpenBotPage(*bot)),
            )],
            Some(NoticeKey::WorktreeRestore(offer)) => self
                .worktree_restore_action(*offer, chrome_ui::notice_restore_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::AbortRestore(offer)) => self
                .abort_restore_action(*offer, chrome_ui::notice_restore_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::WorktreeCreate(creation)) => self
                .worktree_creation_action(*creation, chrome_ui::notice_edit_creation_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::WorktreeSetup(worktree)) => {
                vec![worktree_setup_review::review_action(
                    worktree,
                    chrome_ui::notice_setup_id(entry.id),
                )]
            }
            Some(NoticeKey::WorktreeSetupTerminal(recipe)) => {
                vec![worktree_setup_review::retry_action(
                    recipe,
                    chrome_ui::notice_setup_id(entry.id),
                )]
            }
            Some(key @ (NoticeKey::SignIn(_) | NoticeKey::AccountSignIn(_))) => self
                .sign_in_notice_action(key, chrome_ui::notice_sign_in_id(entry.id))
                .into_iter()
                .collect(),
            Some(NoticeKey::GitHubMissing(project)) => self
                .github_remedy(*project)
                .map(|remedy| {
                    NoticeAction::new(
                        remedy,
                        remedy,
                        chrome_ui::notice_sign_in_id(entry.id),
                        Message::SetUpGitHub(*project),
                    )
                })
                .into_iter()
                .collect(),
            Some(NoticeKey::DiskNearlyFull) if self.offers_finished_worktrees() => {
                vec![NoticeAction::new(
                    "Open settings",
                    "Open the Projects settings, to have finished worktrees deleted",
                    chrome_ui::notice_disk_settings_id(entry.id),
                    Message::NoticeRow(Action::OpenSettings(SettingsCategory::Projects)),
                )]
            }
            Some(NoticeKey::WindowStillOpen(slot)) => vec![NoticeAction::new(
                "Show it",
                "Show the window that is still open",
                chrome_ui::notice_show_window_id(entry.id),
                Message::Device(device_ui::Action::ShowWindow(slot.clone())),
            )],
            Some(NoticeKey::Updated(version)) => vec![NoticeAction::new(
                "What's new",
                format!("Open the release notes of cagents {version}"),
                chrome_ui::notice_release_notes_id(entry.id),
                Message::UpdateUi(update_ui::Action::OpenReleaseNotes(
                    crate::update::release_notes(version),
                )),
            )],
            Some(NoticeKey::UpdateVerification(_)) => {
                self.update_way_on(entry).into_iter().collect()
            }
            Some(NoticeKey::WindowVersionMismatch) if !self.is_reopening_window() => {
                vec![NoticeAction::new(
                    "Reopen window",
                    "Reopen this window",
                    chrome_ui::notice_reopen_window_id(entry.id),
                    Message::ReopenWindow,
                )]
            }
            _ => Vec::new(),
        }
    }

    /// What the row says now.
    fn answer(&self) -> Option<Answer<'_>> {
        let answers = self.standing_answers();
        let source = self
            .notice_row
            .held
            .filter(|held| answers.contains(held))
            .or_else(|| answers.first().copied())?;
        match source {
            Source::Logged(id) => {
                let entry = self.notices.get(id)?;
                let alike = self
                    .notices
                    .answers()
                    .filter(|other| other.id != id && other.shares_cause(entry))
                    .count();
                Some(Answer {
                    source,
                    severity: entry.notice.severity,
                    message: if alike == 0 {
                        Cow::Borrowed(entry.notice.message.as_str())
                    } else {
                        Cow::Owned(with_others(&entry.notice.message, alike))
                    },
                    actions: self.entry_actions(entry),
                    // A failure's words may not fit the row either.
                    detailed: entry.notice.severity.is_failure() || entry.notice.details.is_some(),
                    more: answers.len() - 1 - alike,
                })
            }
            Source::Stop(id) => {
                let stop = self.stop_notice(id)?;
                Some(Answer {
                    source,
                    severity: stop.severity,
                    message: Cow::Owned(stop.message),
                    actions: stop.actions,
                    detailed: stop.severity.is_failure(),
                    more: answers.len() - 1,
                })
            }
        }
    }

    /// Whether the status bar's usage figures make way for what the row says.
    /// Not while one's popover is open, which hangs from it.
    pub(super) fn answer_takes_figures(&self) -> bool {
        self.window_geometry.width < ROOM_FOR_FIGURES
            && self
                .accounts_popup_scope()
                .is_none_or(|scope| scope == super::account_ui::PopupScope::All)
            && !self.standing_answers().is_empty()
    }

    pub(in crate::app) fn has_status_bar_answer(&self) -> bool {
        self.answer().is_some()
    }

    pub(in crate::app) fn notice_row_attended(&self) -> bool {
        self.notice_row.attended
    }

    /// The status bar's answer, in what room its other contents leave. Always
    /// in place, so that a screen reader hears what comes to it, and apart from
    /// it what the phone popover over the status bar comes to say.
    pub(super) fn notice_row(&self) -> Element<'_, Message> {
        let answer = self.answer();
        let announcement = answer.as_ref().map(announcement);
        let content: Element<'_, Message> = match answer {
            Some(answer) => {
                let mut row: Vec<Element<'_, Message>> = vec![
                    answer.severity.mark(design::ROW_ICON_SIZE),
                    crate::interaction::tooltip(
                        crate::ui_controls::FadeText::caption(answer.message.clone())
                            .class(cosmic::theme::Text::Default)
                            .width(Length::Fill),
                        answer.message.clone().into_owned(),
                    ),
                ];
                row.extend(self.answer_controls(answer));
                widget::row::with_children(row)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .into()
            }
            None => iced::widget::Space::new().width(Length::Fill).into(),
        };
        widget::row::with_children(vec![
            self.attended_answer(
                widget::container(content).width(Length::Fill).into(),
                announcement,
            ),
            crate::interaction::said(widget::Id::new("phone.said"), self.phone_said()),
        ])
        .into()
    }

    /// With the status bar hidden, the answer on a card over the foot of the
    /// sidebar, or under the header where the sidebar is too narrow for it:
    /// nowhere the person types, and with nothing moved.
    pub(super) fn notice_card(&self) -> Element<'_, Message> {
        let empty = || iced::widget::Space::new().into();
        if self.settings.show_status_bar {
            return empty();
        }
        let answer = self.answer();
        let announcement = answer.as_ref().map(announcement);
        let sidebar = crate::sidebar::effective_width(
            self.projects_sidebar_mode(),
            self.settings.sidebar_width,
        );
        let beside = self.projects_sidebar_mode() == SidebarMode::Compact;
        let card: Element<'_, Message> = match answer {
            Some(answer) => {
                let words = widget::row::with_children(vec![
                    answer.severity.mark(design::ROW_ICON_SIZE),
                    design::body(answer.message.clone())
                        .width(Length::Fill)
                        .into(),
                ])
                .spacing(space::XS);
                // It lies over the sidebar, whose rows a press on it must not
                // reach.
                crate::interaction::opaque(
                    widget::container(
                        widget::column::with_children(vec![
                            words.into(),
                            widget::row::with_children(self.answer_controls(answer))
                                .spacing(space::XS)
                                .align_y(Alignment::Center)
                                .into(),
                        ])
                        .spacing(space::XS)
                        .align_x(Alignment::End),
                    )
                    .padding(space::S)
                    .width(if beside {
                        CARD_WIDTH
                    } else {
                        sidebar - 2.0 * space::XS
                    })
                    .class(design::elevated()),
                )
            }
            None => empty(),
        };
        let card = self.attended_answer(card, announcement);
        let placed = if beside {
            widget::container(card)
                .align_y(Alignment::Start)
                .padding(Padding {
                    top: design::HEADER_HEIGHT + space::XS,
                    left: sidebar + space::XS,
                    ..Padding::ZERO
                })
        } else {
            widget::container(card)
                .align_y(Alignment::End)
                .padding(space::XS)
        };
        placed.width(Length::Fill).height(Length::Fill).into()
    }

    fn attended_answer<'a>(
        &'a self,
        content: Element<'a, Message>,
        announcement: Option<crate::interaction::Announcement<'a>>,
    ) -> Element<'a, Message> {
        crate::interaction::attended(
            widget::Id::new("notices.row"),
            content,
            announcement,
            self.notice_row.attended,
            |attended| Message::NoticeRow(Action::Attended(attended)),
        )
    }

    /// What the answer offers, then the way to the rest and out.
    fn answer_controls<'a>(&self, answer: Answer<'_>) -> Vec<Element<'a, Message>> {
        let enabled = !self.modal_is_open();
        let control = |label: Cow<'static, str>, name, id: String, quiet, message| {
            widget::button::custom(
                design::caption(label)
                    .class(cosmic::theme::Text::Default)
                    .wrapping(cosmic::iced::widget::text::Wrapping::None),
            )
            .id(widget::Id::new(id))
            .name(name)
            .class(if quiet {
                crate::ui_controls::control_style(false, None)
            } else {
                crate::ui_controls::button::secondary_class()
            })
            .height(CONTROL_HEIGHT)
            .padding(Padding::from([0.0, space::XS]))
            .on_press_maybe(enabled.then_some(message))
            .into()
        };
        let mut controls: Vec<Element<'a, Message>> = answer
            .actions
            .into_iter()
            .take(ROW_ACTIONS)
            .map(|action| {
                control(
                    action.label,
                    action.name,
                    format!("row.{}", action.id),
                    false,
                    action.message,
                )
            })
            .collect();
        let rest: Option<(Cow<'static, str>, Cow<'static, str>)> = match answer.more {
            0 if answer.detailed => Some(("Details".into(), "Show the details in Notices".into())),
            0 => None,
            more => Some((
                format!("and {more} more").into(),
                format!("Show {more} more in Notices").into(),
            )),
        };
        if let Some((label, name)) = rest {
            controls.push(control(
                label,
                name,
                "notices.row.rest".to_owned(),
                true,
                Message::ChromeUi(chrome_ui::Action::ToggleNotices),
            ));
        }
        controls.push(
            crate::ui_controls::icon_button(Icon::Close, "Hide")
                .compact()
                .id(widget::Id::new("notices.row.hide"))
                .on_press_maybe(
                    enabled.then_some(Message::NoticeRow(Action::PutAway(answer.source))),
                )
                .into(),
        );
        controls
    }
}

fn announcement<'a>(answer: &Answer<'a>) -> crate::interaction::Announcement<'a> {
    crate::interaction::Announcement {
        words: match answer.more {
            0 => answer.message.clone(),
            more => format!("{} {more} more in Notices.", answer.message).into(),
        },
        urgent: answer.severity.is_failure(),
    }
}

#[cfg(test)]
impl Cagents {
    /// What the row says: its words, its actions' labels and how many more
    /// wait in Notices.
    pub(super) fn notice_row_says(&self) -> Option<(String, Vec<String>, usize)> {
        self.answer().map(|answer| {
            (
                answer.message.into_owned(),
                answer
                    .actions
                    .into_iter()
                    .map(|action| action.label.into_owned())
                    .collect(),
                answer.more,
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        DAEMON_OUTAGE_ERROR, accessible_nodes, context_inspector_test_app, headless_renderer,
    };
    use super::*;
    use iced_accessibility::accesskit::Role;

    fn app() -> Cagents {
        let mut app = context_inspector_test_app(true);
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = true;
        app.notices.clear();
        drop(app.resize_main_window(1_500.0, 900.0));
        app
    }

    fn raise(app: &mut Cagents, notice: TransientNotice) {
        app.notices.record(notice);
        app.settle_notice_row();
    }

    fn says(app: &Cagents) -> Option<(String, usize)> {
        app.notice_row_says()
            .map(|(message, _, more)| (message, more))
    }

    fn attend(app: &mut Cagents, attended: bool) {
        drop(app.update(Message::NoticeRow(Action::Attended(attended))));
    }

    /// The background service going away fails everything asked of it at
    /// once: that is one thing to say, with whatever else stands counted.
    #[test]
    fn thirty_failures_of_one_cause_in_a_second_are_told_once() {
        let mut app = app();
        raise(
            &mut app,
            TransientNotice::warning(Raised::Asked, "The channel is still in use."),
        );
        let start = Instant::now();
        for index in 0..30 {
            app.notices.record_at(
                TransientNotice::failure(
                    Raised::Asked,
                    format!("Couldn't rename channel {index}."),
                    // However each part puts it.
                    if index % 2 == 0 {
                        DAEMON_OUTAGE_ERROR.to_owned()
                    } else {
                        format!("rename channel {index}: {DAEMON_OUTAGE_ERROR}")
                    },
                ),
                start + Duration::from_millis(33 * index),
            );
        }
        app.settle_notice_row();
        assert_eq!(
            says(&app),
            Some((
                "Couldn't rename channel 29. 29 others failed for the same reason.".into(),
                1
            ))
        );
        let listed = app.listed_notices();
        assert_eq!(listed.len(), 2, "Notices says it once too");
        let Listed::Joined(joined) = &listed[0] else {
            panic!("the thirty are one");
        };
        assert_eq!(joined.len(), 30);
        let first = joined[0].id;
        drop(app.notices_list());

        // Hidden together, and dismissed together.
        drop(app.update(Message::NoticeRow(Action::PutAway(Source::Logged(first)))));
        assert_eq!(says(&app), Some(("The channel is still in use.".into(), 0)));
        assert_eq!(app.notices.len(), 31, "hidden is not dismissed");
        drop(app.update(Message::NoticeRow(Action::DismissAlike(first))));
        assert_eq!(app.notices.len(), 1);
    }

    /// A confirmation that says where the person's work went waits for them,
    /// and leads to how to get it back.
    #[test]
    fn a_kept_confirmation_stays_and_offers_its_details() {
        let mut app = app();
        let start = Instant::now();
        app.notices.record_at(
            TransientNotice::success(Raised::Asked, "Worktree deleted. Unsaved work is kept.")
                .with_details("git branch NAME saved^1")
                .until_dismissed(),
            start,
        );
        app.notices
            .expire(start + NOTICE_SUCCESS_LIFETIME + Duration::from_secs(60));
        app.settle_notice_row();
        assert!(says(&app).is_some());
        assert!(
            accessible_nodes(
                &mut app.notice_row(),
                &headless_renderer(),
                iced::Size::new(900.0, CONTROL_HEIGHT),
            )
            .iter()
            .any(|node| node.node().label() == Some("Show the details in Notices"))
        );
    }

    #[test]
    fn failures_of_different_causes_are_counted_not_joined() {
        let mut app = app();
        for (what, why) in [("a", "disk full"), ("b", "no such file")] {
            raise(
                &mut app,
                TransientNotice::failure(Raised::Asked, format!("Couldn't save {what}."), why),
            );
        }
        assert_eq!(says(&app), Some(("Couldn't save b.".into(), 1)));
        assert_eq!(app.listed_notices().len(), 2);
    }

    /// A failure from a while ago is a failure of its own: a new one of the
    /// same cause neither joins it nor is put away with it.
    #[test]
    fn an_old_failure_does_not_absorb_a_new_one() {
        let mut app = app();
        let start = Instant::now();
        // Each neighbour is near in time; the first and the last are not.
        for (name, after) in [("a", 0), ("b", 50), ("c", 100)] {
            app.notices.record_at(
                TransientNotice::failure(
                    Raised::Asked,
                    format!("Couldn't save {name}."),
                    "disk full",
                ),
                start + Duration::from_secs(after),
            );
        }
        app.settle_notice_row();
        assert_eq!(
            says(&app),
            Some((
                "Couldn't save c. 1 other failed for the same reason.".into(),
                1
            ))
        );
        let listed = app.listed_notices();
        assert_eq!(listed.len(), 2, "each is listed once");
        let Listed::Joined(joined) = &listed[0] else {
            panic!("the last two are one");
        };
        assert_eq!(joined.len(), 2);
        let newest = joined[0].id;
        drop(listed);

        drop(app.update(Message::NoticeRow(Action::PutAway(Source::Logged(newest)))));
        assert_eq!(says(&app), Some(("Couldn't save a.".into(), 0)));
        drop(app.update(Message::NoticeRow(Action::DismissAlike(newest))));
        assert_eq!(app.notices.len(), 1);
    }

    /// Joined failures keep what the newest one offers.
    #[test]
    fn the_newest_of_several_failures_keeps_its_actions() {
        let mut app = app();
        raise(
            &mut app,
            TransientNotice::warning(Raised::Asked, "Couldn't save a.").with_details("disk full"),
        );
        raise(
            &mut app,
            TransientNotice::warning(Raised::Asked, "Couldn't close it in other windows")
                .with_details("disk full")
                .with_key(NoticeKey::SharedWorktreeClose(CardId::new())),
        );
        assert_eq!(
            app.notice_row_says(),
            Some((
                "Couldn't close it in other windows. 1 other failed for the same reason.".into(),
                vec!["Close it there too".into()],
                0
            ))
        );
    }

    fn offers(app: &Cagents) -> Vec<String> {
        app.notice_row_says()
            .map_or_else(Vec::new, |(_, offers, _)| offers)
    }

    /// A notice about a pane leads to it, wherever it is, until it is in
    /// front or closed.
    #[test]
    fn a_notice_about_an_open_pane_leads_to_it() {
        let (mut app, channel) = super::super::tests::alt_tab_test_app();
        app.settings.show_status_bar = true;
        app.refresh_ui.focused = true;
        let [_, feature, channeled] = app
            .durable
            .cards
            .iter()
            .map(|card| card.id)
            .collect::<Vec<_>>()[..]
        else {
            panic!("three terminals");
        };
        for card in [channeled, feature] {
            assert_ne!(app.workspace.focused(), Some(card));
            app.notices.clear();
            raise(
                &mut app,
                TransientNotice::error(Raised::Asked, "Couldn't reconnect.")
                    .with_key(NoticeKey::TerminalStart(card)),
            );
            assert_eq!(offers(&app), ["Open terminal"]);
            drop(app.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
            let entry = app.notices.recent().next().unwrap();
            let [open] = &app.entry_actions(entry)[..] else {
                panic!("one way on");
            };
            let open = open.message.clone();
            drop(app.update(open));
            assert_eq!(app.chrome_ui.open_popup(), None, "Notices makes way for it");
            assert_eq!(app.workspace.focused(), Some(card));
            assert_eq!(offers(&app), [""; 0], "it is in front");
            assert_eq!(app.notices.len(), 1, "going there dismisses nothing");
        }
        assert_ne!(app.durable.active_channel, Some(channel));

        // Withdrawn as the pane closes, or offering nothing if it isn't.
        Arc::make_mut(&mut app.durable)
            .cards
            .retain(|card| card.id != channeled);
        let key = NoticeKey::PrCheckout(channeled);
        assert!(app.open_pane_action(&key, String::new()).is_none());
        assert!(
            app.open_pane_action(&NoticeKey::ClipboardRead, String::new())
                .is_none()
        );
    }

    /// The way to a pane neither splits what failed together nor takes the
    /// place of something to do about it.
    #[test]
    fn the_way_to_a_pane_comes_after_everything_else() {
        let (mut app, _) = super::super::tests::alt_tab_test_app();
        app.settings.show_status_bar = true;
        let cards: Vec<_> = app.durable.cards.iter().map(|card| card.id).collect();
        for card in &cards[1..] {
            raise(
                &mut app,
                TransientNotice::failure(Raised::Asked, "Couldn't reconnect.", "no such host")
                    .with_key(NoticeKey::TerminalStart(*card)),
            );
        }
        assert_eq!(app.listed_notices().len(), 1, "still told as one");
        raise(
            &mut app,
            TransientNotice::warning(Raised::Asked, "Couldn't close it in other windows")
                .with_key(NoticeKey::SharedWorktreeClose(cards[1])),
        );
        let entry = app.notices.recent().next().unwrap();
        let labels: Vec<_> = app
            .entry_actions(entry)
            .into_iter()
            .map(|action| action.label)
            .collect();
        assert_eq!(labels, ["Close it there too", "Open terminal"]);
    }

    /// Work that takes minutes doesn't hide a failure for all of them.
    #[test]
    fn a_failure_comes_before_work_under_way() {
        let mut app = app();
        let start = Instant::now();
        app.notices.record_at(
            TransientNotice::error(Raised::Asked, "Couldn't close “zsh”."),
            start,
        );
        app.notices.record_at(
            TransientNotice::progress(Raised::Asked, NoticeKey::ClipboardRead, "Copying the file…"),
            start + Duration::from_secs(1),
        );
        app.settle_notice_row();
        assert_eq!(says(&app), Some(("Couldn't close “zsh”.".into(), 1)));
        let failed = app.notices.recent().last().unwrap().id;
        drop(app.update(Message::NoticeRow(Action::PutAway(Source::Logged(failed)))));
        assert_eq!(says(&app), Some(("Copying the file…".into(), 0)));
    }

    /// The card lies over the sidebar: a press on its words stays with it.
    #[test]
    fn a_press_on_the_card_does_not_reach_what_is_beneath() {
        use cosmic::iced::advanced::{Layout, Shell, clipboard, layout, widget::Tree};
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};

        let mut app = app();
        app.settings.show_status_bar = false;
        app.chrome_ui.projects_collapsed = false;
        let renderer = headless_renderer();
        let viewport = Rectangle::with_size(Size::new(1_500.0, 900.0));
        let reaches_beneath = |app: &Cagents, point: Point| {
            let beneath: Element<'_, Message> = widget::mouse_area(
                iced::widget::Space::new()
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .on_press(Message::NewTerminal)
            .into();
            let mut element = crate::interaction::layer(beneath, app.notice_card());
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, viewport.size()),
            );
            let mut messages = Vec::new();
            element.as_widget_mut().update(
                &mut tree,
                &Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Layout::new(&node),
                mouse::Cursor::Available(point),
                &renderer,
                &mut clipboard::Null,
                &mut Shell::new(&mut messages),
                &viewport,
            );
            messages
                .iter()
                .any(|message| matches!(message, Message::NewTerminal))
        };
        // Inside the card's padding, at the foot of the sidebar.
        let on_card = Point::new(space::XS + 4.0, 900.0 - space::XS - 4.0);
        assert!(reaches_beneath(&app, on_card), "nothing is there yet");
        raise(
            &mut app,
            TransientNotice::error(Raised::Asked, "Couldn't close “zsh”."),
        );
        assert!(!reaches_beneath(&app, on_card));
        assert!(reaches_beneath(&app, Point::new(900.0, 300.0)));
    }

    /// What nobody asked for waits in Notices, without a word in the row.
    #[test]
    fn background_reports_stay_out_of_the_row() {
        let mut app = app();
        raise(
            &mut app,
            TransientNotice::error(Raised::Background, "Couldn't read usage."),
        );
        assert_eq!(says(&app), None);
        assert_eq!(app.notice_control_severity(), Some(NoticeSeverity::Error));
    }

    #[test]
    fn a_failure_stays_until_it_is_hidden_and_comes_back_when_it_happens_again() {
        let mut app = app();
        let failure = || TransientNotice::warning(Raised::Asked, "Couldn't paste into “zsh”.");
        raise(&mut app, failure());
        app.notices
            .expire(Instant::now() + Duration::from_secs(3_600));
        app.settle_notice_row();
        assert_eq!(says(&app), Some(("Couldn't paste into “zsh”.".into(), 0)));

        let id = app.notices.recent().next().unwrap().id;
        drop(app.update(Message::NoticeRow(Action::PutAway(Source::Logged(id)))));
        assert_eq!(says(&app), None);
        assert_eq!(app.notices.len(), 1, "Notices keeps it");

        raise(&mut app, failure());
        assert_eq!(says(&app), Some(("Couldn't paste into “zsh”.".into(), 0)));
    }

    /// The app running into what the person's own request did is the same
    /// failure: it takes neither the answer from them nor their dismissal.
    #[test]
    fn background_work_failing_alike_leaves_the_answer_as_it_was() {
        let mut app = app();
        let failure = |raised| TransientNotice::error(raised, "Couldn't reload Work.");
        let answer = Some(("Couldn't reload Work.".into(), 0));
        raise(&mut app, failure(Raised::Background));
        assert_eq!(says(&app), None);
        raise(&mut app, failure(Raised::Asked));
        assert_eq!(says(&app), answer);
        raise(&mut app, failure(Raised::Background));
        assert_eq!(says(&app), answer);
        assert_eq!(app.notices.len(), 1);

        let id = app.notices.recent().next().unwrap().id;
        drop(app.update(Message::NoticeRow(Action::PutAway(Source::Logged(id)))));
        raise(&mut app, failure(Raised::Background));
        assert_eq!(says(&app), None);
        raise(&mut app, failure(Raised::Asked));
        assert_eq!(says(&app), answer);
    }

    /// While the pointer or the keyboard is on the answer it neither leaves
    /// nor gives way, so a control doesn't change as it is pressed.
    #[test]
    fn the_answer_the_person_is_on_stays() {
        let mut app = app();
        app.notices.record_at(
            TransientNotice::success(Raised::Asked, "Saved."),
            Instant::now(),
        );
        attend(&mut app, true);
        assert_eq!(app.notices.next_expiry(), None, "it doesn't count down");
        raise(
            &mut app,
            TransientNotice::error(Raised::Asked, "Couldn't close “zsh”."),
        );
        assert_eq!(says(&app), Some(("Saved.".into(), 1)));

        attend(&mut app, false);
        assert!(app.notices.next_expiry().is_some());
        assert_eq!(says(&app), Some(("Couldn't close “zsh”.".into(), 1)));
    }

    /// An answer appearing moves nothing: every pane control is where it was,
    /// with the status bar and without it, in a wide window and a narrow one.
    #[test]
    fn an_answer_moves_nothing_in_the_workspace() {
        for (width, bar) in [(1_500.0, true), (900.0, true), (1_500.0, false)] {
            let mut app = app();
            app.settings.show_status_bar = bar;
            drop(app.resize_main_window(width, 900.0));
            let controls = |app: &Cagents| {
                accessible_nodes(
                    &mut app.view(),
                    &headless_renderer(),
                    iced::Size::new(width, 900.0),
                )
                .iter()
                .map(|node| node.node())
                .filter(|node| node.role() == Role::Button)
                .filter_map(|node| Some((node.label()?.to_owned(), node.bounds()?)))
                .filter(|(_, bounds)| bounds.y1 < 860.0)
                .filter(|(label, _)| {
                    !matches!(label.as_str(), "Hide" | "Show the details in Notices")
                })
                .filter(|(label, _)| !label.starts_with("Notices"))
                .map(|(label, bounds)| (label, format!("{bounds:?}")))
                .collect::<Vec<_>>()
            };
            // The Notices control itself is in the header either way.
            app.notices.record(TransientNotice::error(
                Raised::Background,
                "Couldn't read usage.",
            ));
            app.settle_notice_row();
            let before = controls(&app);
            assert!(before.len() > 4, "{before:?}");
            raise(
                &mut app,
                TransientNotice::error(Raised::Asked, "Couldn't close “zsh”."),
            );
            assert_eq!(controls(&app), before, "width {width}, bar {bar}");
            let nodes = accessible_nodes(
                &mut app.view(),
                &headless_renderer(),
                iced::Size::new(width, 900.0),
            );
            let shown = |label: &str| nodes.iter().any(|node| node.node().label() == Some(label));
            assert!(shown("Couldn't close “zsh”."), "it is announced");
            assert!(shown("Hide"), "it can be put away");
            assert!(shown("Show the details in Notices"));
        }
    }

    #[test]
    fn window_version_mismatch_notice_offers_reopen_window_action() {
        let mut window = app();
        raise(
            &mut window,
            TransientNotice::warning(
                Raised::Asked,
                "Dictation is from a different version of cagents.",
            )
            .with_key(NoticeKey::WindowVersionMismatch),
        );
        let entry = window.notices.recent().next().expect("mismatch notice");
        let [action] = &window.entry_actions(entry)[..] else {
            panic!("expected one Reopen window action");
        };
        assert_eq!(action.label, "Reopen window");
        assert!(matches!(action.message, Message::ReopenWindow));

        // Pressing Reopen window from inside the open Notices popover must
        // close the popover and begin reopening rather than being dropped.
        drop(window.update(Message::ChromeUi(chrome_ui::Action::ToggleNotices)));
        assert_eq!(
            window.chrome_ui.open_popup(),
            Some(chrome_ui::Popup::Notices)
        );
        drop(window.update(Message::ReopenWindow));
        assert_eq!(window.chrome_ui.open_popup(), None);
        assert!(
            window.window_exit.reopen_on_exit || window.window_exit.reopen_dispatched,
            "ReopenWindow from Notices popover must initiate reopen"
        );
        if !window.window_exit.reopen_dispatched {
            // `context_inspector_test_app(true)` has an open pane with no
            // session writer, so close confirmation asks before exiting.
            drop(window.update(Message::CloseWithoutSaving));
            assert!(window.window_exit.reopen_dispatched);
        }

        // Other popups still block ReopenWindow.
        let mut other = app();
        drop(other.update(Message::ChromeUi(chrome_ui::Action::ToggleNewTab)));
        assert_eq!(other.chrome_ui.open_popup(), Some(chrome_ui::Popup::NewTab));
        drop(other.update(Message::ReopenWindow));
        assert!(!other.window_exit.reopen_on_exit);
        assert!(!other.window_exit.reopen_dispatched);
    }
}
