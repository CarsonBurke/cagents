//! Transient notice surfaces, notice log, and session save-health banners.

use super::*;

pub(super) const STATUS_SURFACE_MAX_WIDTH: f32 = 360.0;

/// How wide the card of a pane that failed grows.
pub(super) const FAILED_SURFACE_MAX_WIDTH: f32 = 520.0;

/// The card in the middle of a pane that has only its own state to show, on
/// the surface every other card has.
pub(super) fn pane_card<'a>(
    content: impl Into<Element<'a, Message>>,
    max_width: f32,
) -> widget::Container<'a, Message, cosmic::Theme> {
    widget::container(content)
        .class(design::surface(
            Some(design::raised),
            [design::RADIUS_M; 4],
            true,
        ))
        .max_width(max_width)
        .padding(space::XL)
}

/// Variants are ordered by escalation, so `max` picks the severity a combined
/// surface must present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum NoticeSeverity {
    Success,
    /// Something to know, which neither went well nor needs anyone.
    News,
    /// Work the person started that is still under way, such as copying a
    /// device file here to open it. It ranks above a confirmation, since it
    /// is still going on and the person is waiting for it, and below anything
    /// that needs them.
    Progress,
    Warning,
    Error,
}

impl NoticeSeverity {
    /// The mark a notice of this severity leads with, `size` pixels across,
    /// and the only part of a notice in the severity's colour: the words
    /// beside it are ordinary text. Work under way turns, on the spinner's
    /// own clock, so it asks no redraws of the application.
    pub(super) fn mark<'a>(self, size: u16) -> Element<'a, Message> {
        let tone = self.tone();
        match self.icon() {
            Some(icon) => widget::icon(icon.handle())
                .size(size)
                .class(cosmic::theme::Svg::Custom(std::rc::Rc::new(move |theme| {
                    cosmic::iced::widget::svg::Style {
                        color: Some(tone(theme)),
                    }
                })))
                .into(),
            None => crate::ui_controls::activity_spinner(f32::from(size), tone),
        }
    }

    /// The severity's static glyph. Work under way has none: it turns.
    pub(super) fn icon(self) -> Option<Icon> {
        match self {
            Self::Success => Some(Icon::Check),
            Self::News => Some(Icon::Info),
            Self::Progress => None,
            Self::Warning => Some(Icon::Warning),
            Self::Error => Some(Icon::Error),
        }
    }

    /// The colour of this severity's mark. Work under way takes the accent, as
    /// the rest of the shell draws work the person started.
    pub(super) fn tone(self) -> fn(&cosmic::Theme) -> iced::Color {
        match self {
            Self::Success => design::success_color,
            Self::News => design::muted_color,
            Self::Progress => design::activity_color,
            Self::Warning => design::warning_color,
            Self::Error => design::destructive_color,
        }
    }

    /// Whether something didn't happen, or needs the person.
    pub(super) fn is_failure(self) -> bool {
        self >= Self::Warning
    }
}

/// The operation, and the object it acted on, that a notice reports on.
///
/// A notice raised under a key takes the place of whatever that key last
/// raised: a retry that fails again does not stack a second report, and one
/// that succeeds replaces the failure with its confirmation. Resolving a key
/// withdraws its notice without announcing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoticeKey {
    /// Opening the conversation in this card, or switching its terminal to one.
    ChatAttach(CardId),
    /// Editing a bot, which waits for the draft that is open. That being saved
    /// or discarded withdraws this.
    AutomationDraft,
    /// A scheduled run of this bot that never began. Seeing the bot's page,
    /// which says why, withdraws it.
    BotRunMissed(uuid::Uuid),
    /// Exporting bots to a file or importing them from one. The next that goes
    /// well withdraws this.
    BotFile,
    /// Saving the account that one sign-in produced.
    SignIn(uuid::Uuid),
    /// This account is listed, but needs signing in again before it can be
    /// used. Opening its sign-in withdraws this.
    AccountSignIn(crate::account::AccountId),
    /// Adding an existing account home from the accounts table.
    AccountLink,
    /// Removing or forgetting this account.
    AccountRemove(crate::account::AccountId),
    /// Telling panes whether they are on screen.
    SurfaceVisibility,
    /// Committing this exact project/worktree/path identity.
    GitCommit(ActiveWorktreeKey),
    /// Pushing from this exact worktree identity.
    GitPush(ActiveWorktreeKey),
    /// Creating a worktree, which ended without one. Dismissing its row, and
    /// creating it again from what was typed, withdraw this.
    WorktreeCreate(crate::model::OperationId),
    /// The setup commands of the worktree here, held back for nobody had
    /// trusted them. Running them, and deleting it, withdraw this.
    WorktreeSetup(PathBuf),
    /// The setup commands this was to run, whose terminal didn't open. Trying
    /// again withdraws it.
    WorktreeSetupTerminal(Box<LaunchRecipe>),
    /// Deleting this worktree, which is still there. Deleting it again, and
    /// keeping it, withdraw this.
    WorktreeDelete(crate::model::WorktreeId),
    /// Fetching into this exact worktree identity.
    GitFetch(ActiveWorktreeKey),
    /// Staging or unstaging in this exact worktree identity, which worked.
    /// The next one withdraws it, so that its own result is announced too.
    GitIndex(ActiveWorktreeKey),
    /// Pulling into this exact worktree identity.
    GitPull(ActiveWorktreeKey),
    /// Returning this chat to a terminal, or saving that it did.
    ChatReturn(CardId),
    /// Closing this chat, which the daemon refused.
    ChatClose(CardId),
    /// Closing this pane, which kept it open. A later Close replaces the
    /// report, and the pane closing withdraws it.
    CloseKept(CardId),
    /// What the terminal running in this pane reported about `TerminalTopic`.
    /// The pane closing, or its terminal starting or reconnecting, withdraws
    /// it.
    Terminal(CardId, TerminalTopic),
    /// Several terminals the last terminal theme didn't reach. The next
    /// theme applied replaces it, and each refusing terminal starting or
    /// closing withdraws it once none remain.
    TerminalThemes,
    /// Opening, reloading, or running this non-terminal pane failed. A newer
    /// failure replaces it, and the pane starting, recovering, or closing
    /// withdraws it.
    PaneFailure(CardId),
    /// Unloading this pane while it was out of view, which failed. Showing
    /// the pane again, a later unload, or the pane failing or closing
    /// withdraws it.
    PaneUnload(CardId),
    /// Saving this window's changes, for which the daemon's disk has no room.
    /// The first one saved withdraws it.
    ChangesUnsaved,
    /// Reading the settings file, which holds something cagents can't use. A
    /// later read of it mended withdraws this.
    SettingsFile,
    /// Resetting every setting, or failing to.
    SettingsReset,
    /// Finding the integrated browser, which the last check could not.
    #[cfg(target_os = "linux")]
    BrowserUnavailable,
    /// Browser pages running outside Chromium's sandbox, said once.
    #[cfg(target_os = "linux")]
    BrowserSandbox,
    /// Browser profile storing cookies without a system keyring, said once.
    #[cfg(target_os = "linux")]
    BrowserKeyring,
    /// Taking this page over from its agent. The page becoming the person's,
    /// or its agent going, withdraws it.
    BrowserTakeOver(crate::model::BrowserId),
    /// Saving the reservation for this already running terminal.
    TerminalSave(CardId, TerminalId),
    /// Starting or restoring the terminal in this card.
    TerminalStart(CardId),
    /// Restoring this card from the window's saved state at startup.
    CardRestore(CardId),
    /// Sending a pasted image or dropped files to a terminal's device: one
    /// key per transfer, so the first to finish withdraws only its own.
    TerminalTransfer(uuid::Uuid),
    /// Nothing can be done on GitHub for this project, as its CLI isn't there
    /// or is signed out. GitHub answering for it withdraws this.
    GitHubMissing(ProjectId),
    /// Creating a pull request, and publishing its branch first: one key per
    /// submission, so the first to be answered withdraws only its own.
    PullRequestCreation(uuid::Uuid),
    /// An incoming shared change held behind this editor's unsaved work.
    SharedEditorChange(CardId),
    /// A locally closed worktree pane whose shared close can be retried.
    SharedWorktreeClose(CardId),
    /// Closing this pane, which waits for another pane's close to finish.
    CloseWaiting(CardId),
    /// Closed panes' terminals the window couldn't release yet: one entry,
    /// however many fail at once.
    TerminalRelease,
    /// Putting the conversations that lost their connection back on it.
    ChatReattach,
    /// Saving this window for an update that is about to install, which the
    /// update letting it go again withdraws, or that it couldn't be.
    UpdatePreparation,
    /// A window whose first startup could not verify its recovered workspace.
    StartupRecovery,
    /// Saved panes that still need attention after the window opens.
    StartupPaneRecovery,
    ClipboardRead,
    /// What became of a copy, once the clipboard answered. The next such copy
    /// replaces this, or withdraws it.
    ClipboardWrite,
    /// A slot the workspace has no room for, past Panes side by side.
    SlotLimit,
    /// Saving the window as it closed, which failed. Retrying the close, or
    /// leaving the application, withdraws it so a repeated failure is
    /// announced again.
    WindowCloseSave,
    /// An update waiting for this window to be ready, or for its review to be
    /// answered here once it is. The window getting ready, or the update
    /// ending, withdraws it.
    UpdateWaiting,
    /// A job whose update could not be verified.
    UpdateVerification(String),
    /// cagents was updated to this version.
    Updated(String),
    /// The person went back to this earlier version by choice.
    WentBackByChoice(String),
    /// This version didn't work here, so another one is back.
    WentBack(String),
    /// Updating couldn't begin. Trying again withdraws it.
    UpdateRefused,
    /// Deleting this channel, which stopped short.
    ChannelDelete(crate::model::ChannelId),
    /// Channel deleted, which can still be undone. Undoing that withdraws this.
    ChannelDeleted(crate::model::ChannelId),
    /// Opening this device file in this computer's app.
    DeviceFileOpen(uuid::Uuid),
    /// Saving this copy of a device file, open in this computer's app, back
    /// to the device.
    DeviceCopy(uuid::Uuid),
    /// Watching this copy for new edits to save back to the device.
    DeviceCopyWatch(uuid::Uuid),
    /// Opening the image the app stores itself with this digest, read
    /// from the device, in another app.
    StoredImageOpen(String),
    /// Recreating the worktree at this path, which the device didn't answer.
    /// Reading its project again says how it went.
    DeviceRecreate(PathBuf),
    /// Worktrees deleted with nothing left to bring back. The report of the
    /// next one names them all, so it takes this one's place.
    WorktreesDeleted,
    /// Worktrees whose deletion saved what they held, and bringing them back.
    WorktreeRestore(uuid::Uuid),
    /// Uncommitted edits saved before aborting a Git operation, and restoring
    /// them afterwards.
    AbortRestore(uuid::Uuid),
    /// Reviewing a merged checkout before removing it.
    MergedWorktree(crate::model::WorktreeId),
    /// The window in this slot, which a switch to this one left open. It
    /// closing, or its person keeping both, withdraws this.
    WindowStillOpen(String),
    /// Switching this window to another device, or opening a device's window,
    /// which couldn't be done. What stood in the way being over withdraws
    /// this, and so does trying again.
    DeviceSwitch,
    /// The device's home disk is almost full, said once until it has room.
    DiskNearlyFull,
    /// Preparing to check out the pull request reviewed in this card.
    PrCheckout(CardId),
    /// Finding the chat to ask about something quoted from this card.
    AskedLines(CardId),
    /// Reading this device project, which lost the connection. An outage the
    /// window's banner names withdraws it.
    ProjectLost(ProjectId),
    /// Following this project's Git state as it changes. Its folder being
    /// gone withdraws it.
    GitWatch(ProjectId),
    /// Reading this project's Git status. Its folder being gone withdraws it.
    GitStatus(ProjectId),
    /// Queuing the work of the worktree at this path for stewarding.
    StewardWorktree(PathBuf),
    /// Finding the session that a link names by this ID or start of one.
    /// Opening the link again replaces what became of it.
    SessionLink(String),
    /// The pane that last left the channel this window shows, and the way to
    /// it or back.
    PaneMoved,
    /// Closing this chat with something unsent, which was kept. The chat
    /// taking that back withdraws it.
    KeptDraft(CardId),
    /// A helper (such as dictation or the browser) is from a different version
    /// of cagents than this window. Reopening the window resolves it.
    WindowVersionMismatch,
    /// Something asked for that has to wait. The end of the wait withdraws it.
    Wait(Wait),
    /// Something asked for that is done by itself once it can be. See
    /// [`held_press`](super::held_press).
    HeldPress(u64),
}

/// What a refusal asks the reader to wait for. The advice is wrong once the
/// wait is over, so its notice goes then: see [`Cagents::report_wait`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Wait {
    /// The file in this pane is being saved, or a rename or a fix made there
    /// changes files.
    Save(CardId),
    /// The file in this pane is being saved or compared, which keeps a line
    /// of it from being shown.
    Line(CardId),
    /// The terminal in this pane is starting.
    TerminalStart(CardId),
    /// This pane is opening, closing or changing views.
    PaneChange(CardId),
    /// The project at this repository is opening again.
    ProjectOpening(PathBuf),
    /// The project at this repository is closing.
    ProjectClosing(PathBuf),
    /// Work on another device.
    DeviceOperation,
    /// A chat is opening from the list of saved ones.
    Resume,
    /// Files are being changed, or their recovery needs the reader.
    FileChange,
}

impl NoticeKey {
    /// The pane this reports on, open or not.
    pub(super) fn pane(&self) -> Option<CardId> {
        match self {
            Self::ChatAttach(card)
            | Self::ChatReturn(card)
            | Self::ChatClose(card)
            | Self::CloseKept(card)
            | Self::Terminal(card, _)
            | Self::PaneFailure(card)
            | Self::PaneUnload(card)
            | Self::TerminalSave(card, _)
            | Self::TerminalStart(card)
            | Self::CardRestore(card)
            | Self::SharedEditorChange(card)
            | Self::SharedWorktreeClose(card)
            | Self::CloseWaiting(card)
            | Self::PrCheckout(card)
            | Self::AskedLines(card)
            | Self::Wait(
                Wait::Save(card)
                | Wait::Line(card)
                | Wait::TerminalStart(card)
                | Wait::PaneChange(card),
            ) => Some(*card),
            _ => None,
        }
    }
}

/// What a pane's terminal notice is about. Each holds its own report, so an
/// answer to the reader's typing can't replace, or expire in place of, the
/// report that the program ended or the terminal failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TerminalTopic {
    /// The terminal failed, or its program ended unasked.
    Runtime,
    /// What the pane could keep or show of a finished program's output.
    Output,
    /// Input, pastes, drops, copies and searches it refused or held back.
    Input,
    /// Typing that a dropped connection may have lost. It stands until the
    /// reader dismisses it or closes the pane.
    Typing,
    /// The terminal theme, which didn't reach it. Applying a theme to it
    /// again withdraws it.
    Theme,
    /// Marking its new output as read, which failed. A later success
    /// withdraws it.
    Unread,
}

impl TerminalTopic {
    /// What no longer holds once the terminal has started or reconnected.
    pub(super) const RECOVERABLE: [Self; 5] = [
        Self::Runtime,
        Self::Output,
        Self::Input,
        Self::Theme,
        Self::Unread,
    ];
}

/// Why a [`NoticeKey::CloseKept`] notice is currently standing. When the
/// condition clears, the notice retires automatically without disturbing
/// unrelated close refusals on the same pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CloseKeptCondition {
    Transferring,
    ReviewCheckout,
    ViewsConnecting,
    UpdatePrepared,
}

/// Who a notice is for, which every place that raises one says: nothing
/// guesses it, since either guess hides something. An answer taken for
/// background work goes unseen, and background work taken for an answer
/// interrupts someone who asked for nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Raised {
    /// It answers something the person did: pressed, dropped, typed, or set
    /// going earlier and is still waiting on. Said in the status bar as it
    /// happens, whatever else is wrong; see [`notice_row`](super::notice_row).
    Asked,
    /// The app's own work: a poll, a reconnect, a restore, another window's
    /// change. It waits in Notices, and gives way to the health banner when
    /// that already says it.
    Background,
}

impl Raised {
    /// For work that either the person or the app may have started.
    pub(super) fn asked_if(asked: bool) -> Self {
        if asked { Self::Asked } else { Self::Background }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TransientNotice {
    pub(super) raised: Raised,
    pub(super) severity: NoticeSeverity,
    /// What happened, in the reader's terms.
    pub(super) message: String,
    /// The underlying reason as the failing component reported it, for a
    /// bug report or a search; drawn beneath the message.
    pub(super) details: Option<String>,
    pub(super) key: Option<NoticeKey>,
    pub(super) close_kept_while: Option<CloseKeptCondition>,
    pub(super) merged_worktree_fingerprint: Option<String>,
    /// Daemon attention notice mirrored into this in-app notice, so dismissing
    /// or viewing it acknowledges it in the daemon's durable journal too.
    pub(super) daemon_notice_id: Option<uuid::Uuid>,
    /// Whether a confirmation stays until it is dismissed, because it says
    /// something the reader may need later, such as where their work is.
    pub(super) kept: bool,
}

/// Notices retained for review. Bounded because nothing else bounds them: the
/// shell raises a notice from hundreds of call sites, several of them on
/// per-frame or per-poll paths. One cause can fail dozens at once, which the
/// notices show as one.
pub(super) const NOTICE_LOG_CAPACITY: usize = 100;

/// How long a confirmation stays before it retires on its own: long enough to
/// read one sentence, short enough that a success glyph in the header still
/// means something just happened.
pub(super) const NOTICE_SUCCESS_LIFETIME: Duration = Duration::from_secs(6);

/// How long a confirmation that offers something to press stays: long enough
/// to read it, decide and reach for the control.
pub(super) const NOTICE_OFFER_LIFETIME: Duration = Duration::from_secs(15);

/// How far apart two failures of one cause can be and still be one event. A
/// service that failed an hour ago and fails again now has failed twice.
pub(super) const ONE_FAILURE_WITHIN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LoggedNotice {
    pub(super) id: u64,
    pub(super) notice: TransientNotice,
    /// Repeats of an identical message collapse onto one entry rather than
    /// flooding the log; a failing poll would otherwise evict everything else.
    pub(super) repeats: u32,
    /// When it was last raised.
    pub(super) raised_at: Instant,
    /// When a confirmation retires. Other notices stay until they resolve or
    /// the reader dismisses them.
    pub(super) expires_at: Option<Instant>,
    /// Taken out of the status bar by the reader, who can still find it in
    /// Notices. It comes back there only if it happens again.
    pub(super) put_away: bool,
    /// Whether the background service didn't answer, however the failing
    /// component put it.
    pub(super) unanswered: bool,
}

impl LoggedNotice {
    /// Whether this failed for the reason `other` did and at about the same
    /// time, so that the two are one thing gone wrong, told once.
    pub(super) fn shares_cause(&self, other: &Self) -> bool {
        let apart = self
            .raised_at
            .max(other.raised_at)
            .duration_since(self.raised_at.min(other.raised_at));
        self.notice.severity.is_failure()
            && other.notice.severity.is_failure()
            && apart <= ONE_FAILURE_WITHIN
            && (self.unanswered && other.unanswered
                || self.notice.details.is_some() && self.notice.details == other.notice.details)
    }

    pub(super) fn worktree_close_retry(&self) -> Option<CardId> {
        match self.notice.key {
            Some(NoticeKey::SharedWorktreeClose(card))
                if self.notice.severity == NoticeSeverity::Warning =>
            {
                Some(card)
            }
            _ => None,
        }
    }
}

/// The shell's notice history: a bounded ring plus the identity counter that
/// lets a dismiss request name exactly one entry.
#[derive(Debug, Default)]
pub(super) struct NoticeLog {
    pub(super) entries: VecDeque<LoggedNotice>,
    pub(super) next_id: u64,
    /// Since when confirmations have stopped counting down, because nobody
    /// could be reading them: the window is in the background, or the reader
    /// has the notices open. A confirmation gets its whole lifetime in front
    /// of someone who can see it.
    pub(super) paused_at: Option<Instant>,
}

impl NoticeLog {
    pub(super) fn record(&mut self, notice: TransientNotice) {
        self.record_at(notice, Instant::now());
    }

    pub(super) fn record_at(&mut self, notice: TransientNotice, now: Instant) {
        // Recorded while paused, a confirmation's countdown starts with the
        // resume: `resume` moves every deadline on by the pause's length.
        let counted_from = self.paused_at.unwrap_or(now);
        // Work under way stays until its operation resolves it, however long
        // it takes: the person is waiting on it.
        // A failure stays too, however small: only the reader or its own
        // operation knows that it has been dealt with.
        let expires_at = notice.lifetime().map(|lifetime| counted_from + lifetime);
        // A keyed notice takes over its key's entry, whatever either says, so
        // a key never holds more than one. An unkeyed one only collapses onto
        // an identical message. Scanning the whole log rather than only its
        // tail is what makes that survive interleaving: a poll that raises two
        // failures in turn would otherwise alternate them forever and fill the
        // log with copies. The repeat moves to the back because the user cares
        // that it is happening now, and `recent` reads newest first.
        let previous = self
            .entries
            .iter()
            .position(|entry| match notice.key.as_ref() {
                Some(key) => entry.notice.key.as_ref() == Some(key),
                None => entry.notice.says_the_same_as(&notice),
            });
        if let Some(index) = previous {
            let mut entry = self.entries.remove(index).expect("index came from the log");
            if entry.notice.says_the_same_as(&notice) {
                // Work under way raised again is the same work, not a repeat:
                // "Repeated 2 times" would read as a second copy running.
                if notice.severity != NoticeSeverity::Progress {
                    entry.repeats = entry.repeats.saturating_add(1);
                    // The app failing at it too is no news to someone who
                    // put the answer to their own request away.
                    entry.put_away &= notice.raised == Raised::Background;
                }
                // Nor does it stop being the answer to that request.
                if notice.raised == Raised::Asked {
                    entry.notice.raised = Raised::Asked;
                }
                entry.raised_at = now;
                entry.expires_at = expires_at;
                self.entries.push_back(entry);
                return;
            }
            // Replaced: the new report gets an identity of its own, so a
            // Dismiss aimed at the old one cannot remove it.
        }
        self.next_id = self.next_id.wrapping_add(1);
        let unanswered = notice.severity.is_failure()
            && std::iter::once(&notice.message)
                .chain(&notice.details)
                .any(|text| crate::daemon_health::is_transport_failure(text));
        self.entries.push_back(LoggedNotice {
            id: self.next_id,
            notice,
            repeats: 1,
            raised_at: now,
            expires_at,
            put_away: false,
            unanswered,
        });
        while self.entries.len() > NOTICE_LOG_CAPACITY {
            // The notice just recorded always stays: it is what the reader is
            // being told now. Among the rest the oldest entry of the lowest
            // severity goes first, so a run of confirmations or warnings
            // cannot push out a failure that nothing has resolved. Work under
            // way goes last of all: its operation is still running and will
            // resolve it, and running operations are few.
            let earlier = self.entries.len() - 1;
            let index = self
                .entries
                .iter()
                .take(earlier)
                .enumerate()
                .min_by_key(|(_, entry)| {
                    let severity = entry.notice.severity;
                    (severity == NoticeSeverity::Progress, severity)
                })
                .map(|(index, _)| index)
                .expect("an overflowing log holds more than the new entry");
            self.entries.remove(index);
        }
    }

    /// Stops confirmations counting down from `now`; see `paused_at`.
    pub(super) fn pause(&mut self, now: Instant) {
        self.paused_at.get_or_insert(now);
    }

    /// Lets confirmations count down again from where they stopped.
    pub(super) fn resume(&mut self, now: Instant) {
        let Some(since) = self.paused_at.take() else {
            return;
        };
        let paused = now.saturating_duration_since(since);
        for expiry in self
            .entries
            .iter_mut()
            .filter_map(|entry| entry.expires_at.as_mut())
        {
            *expiry += paused;
        }
    }

    /// Whether `key` has a report standing.
    pub(super) fn has(&self, key: NoticeKey) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.notice.key.as_ref() == Some(&key))
    }

    /// Whether the report standing for `key` says `message`.
    pub(super) fn says(&self, key: NoticeKey, message: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.notice.key.as_ref() == Some(&key) && entry.notice.message == message)
    }

    /// Withdraws whatever `key` last reported, because its condition no
    /// longer holds.
    pub(super) fn resolve(&mut self, key: NoticeKey) {
        self.entries
            .retain(|entry| entry.notice.key.as_ref() != Some(&key));
    }

    /// Withdraws a [`NoticeKey::CloseKept`] notice on `card` only when it was
    /// filed for `condition`, leaving unrelated close refusals intact.
    pub(super) fn resolve_close_kept_if(&mut self, card: CardId, condition: CloseKeptCondition) {
        self.entries.retain(|entry| {
            !(entry.notice.key == Some(NoticeKey::CloseKept(card))
                && entry.notice.close_kept_while == Some(condition))
        });
    }

    /// Retires every confirmation due by `now`. Nothing is due while paused,
    /// which also discards a timer that fired just before the pause began.
    pub(super) fn expire(&mut self, now: Instant) {
        if self.paused_at.is_some() {
            return;
        }
        self.entries
            .retain(|entry| entry.expires_at.is_none_or(|expiry| expiry > now));
    }

    /// When the next confirmation is due to retire: never while paused, and
    /// never with no confirmation waiting, so neither arms a timer.
    pub(super) fn next_expiry(&self) -> Option<Instant> {
        if self.paused_at.is_some() {
            return None;
        }
        self.entries
            .iter()
            .filter_map(|entry| entry.expires_at)
            .min()
    }

    pub(super) fn dismiss(&mut self, id: u64) {
        self.entries.retain(|entry| entry.id != id);
    }

    pub(super) fn get(&self, id: u64) -> Option<&LoggedNotice> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    /// What the reader is owed an answer to and hasn't put away, newest first.
    pub(super) fn answers(&self) -> impl Iterator<Item = &LoggedNotice> {
        self.recent()
            .filter(|entry| entry.notice.raised == Raised::Asked && !entry.put_away)
    }

    /// Takes the notice of `id` out of the status bar, with every other there
    /// for the same reason. They stay in Notices.
    pub(super) fn put_away(&mut self, id: u64) {
        let Some(shown) = self.get(id).cloned() else {
            return;
        };
        for entry in &mut self.entries {
            entry.put_away |= entry.id == id || entry.shares_cause(&shown);
        }
    }

    pub(super) fn clear(&mut self) {
        self.entries
            .retain(|entry| !entry.notice.can_be_dismissed());
    }

    /// Newest first: the log reads downward from the most recent event.
    ///
    /// Confirmations expire once shown. Everything else stays until its
    /// operation resolves it or the reader dismisses it.
    pub(super) fn recent(&self) -> impl Iterator<Item = &LoggedNotice> {
        self.entries.iter().rev()
    }

    pub(super) fn severity(&self) -> Option<NoticeSeverity> {
        self.entries.iter().map(|entry| entry.notice.severity).max()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SaveHealthState {
    pub(super) database_path: Option<PathBuf>,
    pub(super) revision: u64,
    pub(super) health: SessionSaveHealth,
    pub(super) last_successful_flush_at_unix_ms: Option<i64>,
    pub(super) quarantined: Vec<QuarantinedWrite>,
    pub(super) retry_requested: bool,
}

impl SaveHealthState {
    pub(super) fn new(database_path: PathBuf) -> Self {
        Self {
            database_path: Some(database_path),
            revision: 0,
            health: SessionSaveHealth::Healthy,
            last_successful_flush_at_unix_ms: None,
            quarantined: Vec::new(),
            retry_requested: false,
        }
    }

    pub(super) fn writer_unavailable(database_path: Option<PathBuf>) -> Self {
        Self {
            database_path,
            revision: 1,
            health: SessionSaveHealth::WriterUnavailable,
            last_successful_flush_at_unix_ms: None,
            quarantined: Vec::new(),
            retry_requested: false,
        }
    }

    /// Whether this window has nothing to read its saved state from, nor to
    /// write it to.
    pub(super) fn writer_is_unavailable(&self) -> bool {
        self.health == SessionSaveHealth::WriterUnavailable
    }

    pub(super) fn apply(&mut self, event: SessionSaveHealthEvent) -> bool {
        if event.revision <= self.revision {
            return false;
        }
        self.revision = event.revision;
        if event.last_successful_flush_at_unix_ms.is_some() {
            self.last_successful_flush_at_unix_ms = event.last_successful_flush_at_unix_ms;
        }
        // Recovery is a user-visible fact, not a transient edge. A later
        // healthy flush updates its timestamp but cannot erase it before the
        // person has acknowledged that persistence resumed.
        if !matches!(
            (&self.health, &event.health),
            (
                SessionSaveHealth::Recovered { .. },
                SessionSaveHealth::Healthy
            )
        ) {
            self.health = event.health;
        }
        self.quarantined = event.quarantined;
        self.retry_requested = false;
        true
    }

    /// Whether a retry can do anything the lane will not do on its own: after
    /// its automatic attempts ran out, or for a write storage refused. A
    /// writer that stopped would take the request and never answer it, leaving
    /// the notice waiting for good.
    pub(super) fn offers_retry(&self) -> bool {
        !self.retry_requested
            && match self.health {
                SessionSaveHealth::RetryExhausted { .. } => true,
                SessionSaveHealth::WriterUnavailable => false,
                _ => !self.quarantined.is_empty(),
            }
    }

    pub(super) fn request_retry(&mut self, session: &SessionRuntime) -> bool {
        if !self.offers_retry() {
            return false;
        }
        self.retry_requested = session.retry_save();
        self.retry_requested
    }

    pub(super) fn acknowledge_recovery(&mut self) -> bool {
        if matches!(self.health, SessionSaveHealth::Recovered { .. }) {
            self.health = SessionSaveHealth::Healthy;
            true
        } else {
            false
        }
    }

    pub(super) fn is_visible(&self) -> bool {
        !matches!(self.health, SessionSaveHealth::Healthy) || !self.quarantined.is_empty()
    }

    /// Whether storage refused part of the window's own state, which a
    /// terminal handoff has to be committed in.
    pub(super) fn window_state_refused(&self) -> bool {
        self.quarantined
            .iter()
            .any(|write| write.subject.is_window_state())
    }
}

/// The daemon hasn't yet heard that this window saved terminals it started.
/// Nothing is lost: the window tells it again once saving works.
pub(super) fn terminal_handoff_pending_notice(error: String) -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        "This window couldn't yet confirm that it saved its new terminals. It will try again once saving works.",
    )
    .with_cause(error)
}

/// A card the window's saved state could not restore. The notice stands until
/// the card opens here anyway, as a pane another window or the daemon still
/// holds does, and then the copy that arrived replaces the unreadable one.
pub(super) fn card_restore_notice(
    warning: &cagents_window_store::RestoreWarning,
) -> TransientNotice {
    use cagents_window_store::RestoreProblem;
    let title = &warning.title;
    match &warning.problem {
        RestoreProblem::Missing => TransientNotice::warning(
            Raised::Background,
            format!("Could not restore “{title}”: its saved record is missing."),
        ),
        RestoreProblem::Unreadable(reason) => TransientNotice::warning(
            Raised::Background,
            format!("Could not restore “{title}”. Its saved data is kept."),
        )
        .with_details(reason.clone()),
    }
    .with_key(NoticeKey::CardRestore(warning.card))
}

/// This window's saved data was damaged, and a new file has what could still
/// be read of it. The damaged one is `kept`.
pub(super) fn damaged_window_notice(kept: &std::path::Path) -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        "This window's saved data was damaged. What could still be read is back.",
    )
    .with_details(format!(
        "Your chats and terminals are not affected, but panes, or messages you hadn't sent, can be missing. The damaged file is kept at {}.",
        kept.display()
    ))
}

/// This window opened without the panes it showed last, because it stopped
/// each time it opened with them.
pub(super) fn keeps_stopping_notice() -> TransientNotice {
    TransientNotice::warning(
        Raised::Background,
        "cagents kept stopping as it opened, so it didn't show your last panes this time.",
    )
    .with_details(
        "Nothing is lost: open them again from the sidebar. If cagents stops again right after you open one, that pane may be the cause.",
    )
}

/// The background service replaced its damaged registry, as `report` has it.
pub(super) fn damaged_registry_notice(report: &crate::damaged_database::Report) -> TransientNotice {
    use crate::damaged_database::Loss;
    let lost = match report.loss {
        Loss::Arrangement => "Panes, channels, projects or saved commands can be missing.",
        Loss::Work => {
            "Agents that were working are marked as interrupted, so nothing is done twice. Messages that were waiting for an agent, panes, channels, projects or saved commands can be missing."
        }
        Loss::Automations => {
            "Automations are off so that none runs twice: check them and turn on the ones you want. Agents that were working are marked as interrupted. Messages that were waiting for an agent, panes, channels, projects or saved commands can be missing."
        }
        Loss::Everything => {
            "Your automations, saved commands and the agents' records couldn't be read. Panes, channels and projects come back only as far as a window had them open."
        }
    };
    TransientNotice::warning(
        Raised::Background,
        if report.loss == Loss::Everything {
            "The background service's saved data was damaged and it started with new data."
        } else {
            "The background service's saved data was damaged. What could still be read is back."
        },
    )
    .with_details(format!(
        "{lost} Conversations are not affected. The damaged file is kept at {}.",
        report.kept.display()
    ))
}

/// Says that panes this window showed of other devices are missing from it,
/// if `unread` layouts of theirs could not be restored. Not a count of
/// devices: a damaged value may have held any number of them.
pub(super) fn device_layouts_restore_notice(unread: usize) -> Option<TransientNotice> {
    (unread > 0).then(|| {
        TransientNotice::warning(
            Raised::Background,
            "Could not restore some panes this window showed from other devices.",
        )
        .with_details(
            "Those devices still have their terminals and chats; only where this window showed them is missing.",
        )
    })
}

pub(super) fn chat_return_unsaved_notice(card: CardId) -> TransientNotice {
    TransientNotice::error(Raised::Background, "A chat's move to a terminal is not saved")
        .with_details(
            "The terminal is still running. Leave this pane open until cagents can save again; Notices says what is stopping it.",
        )
        .with_key(NoticeKey::ChatReturn(card))
}

impl TransientNotice {
    pub(super) fn new(
        raised: Raised,
        severity: NoticeSeverity,
        message: impl Into<String>,
    ) -> Self {
        Self {
            raised,
            severity,
            message: message.into(),
            details: None,
            key: None,
            close_kept_while: None,
            merged_worktree_fingerprint: None,
            daemon_notice_id: None,
            kept: false,
        }
    }

    /// Whether this reports what `other` does, whoever either is for.
    fn says_the_same_as(&self, other: &Self) -> bool {
        let Self {
            raised: _,
            severity,
            message,
            details,
            key,
            close_kept_while,
            merged_worktree_fingerprint,
            daemon_notice_id,
            kept,
        } = self;
        *severity == other.severity
            && *message == other.message
            && *details == other.details
            && *key == other.key
            && *close_kept_while == other.close_kept_while
            && *merged_worktree_fingerprint == other.merged_worktree_fingerprint
            && *daemon_notice_id == other.daemon_notice_id
            && *kept == other.kept
    }

    /// Keeps the notice until it is dismissed; see [`Self::kept`].
    pub(super) fn until_dismissed(mut self) -> Self {
        self.kept = true;
        self
    }

    /// Whether the person can put it away. One on a press that waits stays
    /// until that is carried out or called off, for it is where that is done.
    pub(super) fn can_be_dismissed(&self) -> bool {
        !matches!(self.key, Some(NoticeKey::HeldPress(_)))
    }

    /// How long the notice stays when nobody dismisses it: `None` for a
    /// failure and what is [kept](Self::kept), which wait for them, and for
    /// work still under way.
    fn lifetime(&self) -> Option<Duration> {
        let passes = matches!(
            self.severity,
            NoticeSeverity::Success | NoticeSeverity::News
        );
        (passes && !self.kept).then_some(match self.key {
            Some(
                NoticeKey::PaneMoved
                | NoticeKey::KeptDraft(_)
                | NoticeKey::ChannelDeleted(_)
                | NoticeKey::Updated(_)
                | NoticeKey::BotRunMissed(_),
            ) => NOTICE_OFFER_LIFETIME,
            _ => NOTICE_SUCCESS_LIFETIME,
        })
    }

    pub(super) fn with_workspace_error(self, error: String) -> Self {
        let details = if crate::daemon_health::is_transport_failure(&error) {
            format!("Try again once cagents reconnects.\n{error}")
        } else {
            error
        };
        self.with_details(details)
    }

    /// Whether the daemon's health banner, showing `health`, says all this
    /// notice would. It never can for an answer: it doesn't say that what the
    /// person asked for failed, and it goes once the daemon responds.
    pub(super) fn replaced_by(&self, health: &crate::daemon_health::State) -> bool {
        self.raised == Raised::Background
            && std::iter::once(&self.message)
                .chain(&self.details)
                .any(|text| crate::daemon_health::replaces_notice(health, text))
    }

    /// Ties the notice to the operation that raised it; see [`NoticeKey`].
    pub(super) fn with_key(mut self, key: NoticeKey) -> Self {
        self.key = Some(key);
        self
    }

    /// Marks a [`NoticeKey::CloseKept`] notice as bound to a transient
    /// condition so it withdraws once that condition clears.
    pub(super) fn while_close_kept(mut self, condition: CloseKeptCondition) -> Self {
        self.close_kept_while = Some(condition);
        self
    }

    pub(super) fn merged_worktree_acknowledgement(
        &self,
    ) -> Option<(crate::model::WorktreeId, &str)> {
        let Some(NoticeKey::MergedWorktree(worktree)) = self.key else {
            return None;
        };
        Some((worktree, self.merged_worktree_fingerprint.as_deref()?))
    }

    pub(super) fn with_details(mut self, details: impl Into<String>) -> Self {
        self.details = Some(details.into());
        self
    }

    pub(super) fn success(raised: Raised, message: impl Into<String>) -> Self {
        Self::new(raised, NoticeSeverity::Success, message)
    }

    /// Work under way, reported under `key`. It never expires, so the key is
    /// what withdraws it, or replaces it with the outcome, once the work ends.
    pub(super) fn progress(raised: Raised, key: NoticeKey, message: impl Into<String>) -> Self {
        Self::new(raised, NoticeSeverity::Progress, message).with_key(key)
    }

    pub(super) fn warning(raised: Raised, message: impl Into<String>) -> Self {
        Self::new(raised, NoticeSeverity::Warning, message)
    }

    pub(super) fn error(raised: Raised, message: impl Into<String>) -> Self {
        Self::new(raised, NoticeSeverity::Error, message)
    }

    /// A failure told in two parts: `message` says, in the reader's terms,
    /// what didn't happen and what they can do about it; `cause` is the
    /// failing component's own report, kept beneath it for a bug report or a
    /// search. Raw error text never leads a notice built this way.
    pub(super) fn failure(
        raised: Raised,
        message: impl Into<String>,
        cause: impl std::fmt::Display,
    ) -> Self {
        Self::error(raised, message).with_cause(cause)
    }

    /// The notice as one block of text, its details beneath its message, for
    /// a surface with a single line of its own, like the device dialog's.
    pub(super) fn into_text(self) -> String {
        match self.details {
            Some(details) => format!("{}\n{details}", self.message),
            None => self.message,
        }
    }

    /// Keeps `cause`, a component's own report of what went wrong, beneath
    /// the message. A lost daemon connection also says that trying again
    /// once cagents reconnects is the way forward, unless the message
    /// already asks for a retry and would say it twice.
    pub(super) fn with_cause(self, cause: impl std::fmt::Display) -> Self {
        let cause = cause.to_string();
        if self.message.contains("Try again") || self.message.contains("to retry") {
            self.with_details(cause)
        } else {
            self.with_workspace_error(cause)
        }
    }
}

pub(super) fn unix_time_label(value: i64) -> String {
    let seconds = value.div_euclid(1_000);
    let milliseconds = value.rem_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_date_from_unix_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{milliseconds:03} UTC")
}

/// Converts days since 1970-01-01 to the proleptic Gregorian calendar.
pub(super) fn civil_date_from_unix_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}

pub(super) fn last_success_label(value: Option<i64>) -> String {
    value.map_or_else(|| "none in this run".to_owned(), unix_time_label)
}

/// The mark a notice in place leads with.
pub(super) const NOTICE_ICON_SIZE: u16 = 16;

/// The narrowest width a notice's body keeps beside its action before the
/// action moves beneath it.
const NOTICE_MIN_BODY_WIDTH: f32 = 160.0;

/// A notice in place: its mark, its words and its controls on a raised
/// surface. The severity's colour is the mark's alone, so that a notice reads
/// as text to be read and not as an alarm, and its controls look as they do
/// anywhere else.
pub(super) fn notice_surface<'a>(
    severity: NoticeSeverity,
    body: Element<'a, Message>,
    action: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    notice_surface_with_footer(severity, body, action, None)
}

/// [`notice_surface`], with `footer` beneath the body and its action, as wide
/// as both, for what the action beside the body would leave too little room.
pub(super) fn notice_surface_with_footer<'a>(
    severity: NoticeSeverity,
    body: Element<'a, Message>,
    action: Option<Element<'a, Message>>,
    footer: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    notice_surface_of(severity.mark(NOTICE_ICON_SIZE), body, action, footer)
}

/// [`notice_surface`] for something to know that is neither done, under way
/// nor wrong, led by `mark` in the text's own colour.
pub(super) fn notice_surface_marked<'a>(
    mark: Element<'a, Message>,
    body: Element<'a, Message>,
    action: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    notice_surface_of(mark, body, action, None)
}

fn notice_surface_of<'a>(
    mark: Element<'a, Message>,
    body: Element<'a, Message>,
    action: Option<Element<'a, Message>>,
    footer: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let main: Element<'a, Message> = match action {
        Some(action) => crate::ui_controls::labeled_controls(body, [action])
            .min_label(NOTICE_MIN_BODY_WIDTH)
            .label_gap(space::S)
            .stacked_gap(space::XS)
            .stacked_align(iced::alignment::Horizontal::Left)
            .into(),
        None => body,
    };
    let row: Element<'a, Message> = widget::row::with_children(vec![mark, main])
        .align_y(Alignment::Center)
        .spacing(space::S)
        .into();
    let content = match footer {
        // Aligned with the body, past the severity icon.
        Some(footer) => widget::column::with_children(vec![
            row,
            widget::row::with_children(vec![
                iced::widget::Space::new()
                    .width(f32::from(NOTICE_ICON_SIZE) + space::S)
                    .into(),
                footer,
            ])
            .width(Length::Fill)
            .into(),
        ])
        .spacing(space::XS)
        .into(),
        None => row,
    };
    widget::container(content)
        .class(cosmic::theme::Container::custom(|theme| {
            let ink: iced::Color = theme.current_container().on.into();
            cosmic::iced::widget::container::Style {
                icon_color: Some(ink),
                text_color: Some(ink),
                background: Some(iced::Background::Color(design::raised(theme))),
                border: iced::Border {
                    width: design::BORDER_WIDTH,
                    color: design::rule(theme),
                    radius: design::RADIUS_S.into(),
                },
                ..Default::default()
            }
        }))
        .padding(space::M)
        .width(Length::Fill)
        .into()
}

/// Notice text the user has to read and often copy.
///
/// Not `design::body`: notice bodies carry database paths, URLs and error
/// strings, so they must be selectable, as the chat transcript's are. Few
/// notices have a Copy for them, so Tab stops on them too.
pub(super) fn notice_body<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::selectable_text(text)
        .focus_stop(true)
        .size(design::text_body())
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// What a confirmation would lose, in the warning color.
pub(super) fn notice_warning<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::text::body(text)
        .size(design::text_body())
        .class(cosmic::theme::Text::Custom(design::warning_text))
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// A failure or blocking verdict the person needs to see, in the destructive color.
pub(super) fn notice_error<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::text::body(text)
        .size(design::text_body())
        .class(cosmic::theme::Text::Custom(design::destructive_text))
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// Calm status text at body size, such as checks still running.
pub(super) fn notice_muted<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    widget::text::body(text)
        .size(design::text_body())
        .class(cosmic::theme::Text::Custom(design::muted_text))
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .into()
}

/// The command a notice ends with, on its own line across the notice's
/// whole width, with a control, `copy_id`, that copies it (see
/// [`command_text`]).
pub(super) fn notice_command<'a>(command: &'a str, copy_id: widget::Id) -> Element<'a, Message> {
    command_text::command_row(
        command,
        crate::ui_controls::icon_button(Icon::Copy, "Copy command")
            .id(copy_id)
            .name(format!("Copy the command {command}"))
            .on_press(Message::ChromeUi(chrome_ui::Action::CopyCommand(
                command.to_owned(),
            )))
            .into(),
        design::raised,
    )
}
/// Selectable equivalent of `design::caption`: diagnostic detail the user
/// needs to copy into a bug report, a shell, or a search.
pub(super) fn notice_detail<'a>(text: impl Into<Cow<'a, str>> + 'a) -> Element<'a, Message> {
    notice_detail_text(text).into()
}

fn notice_detail_text<'a>(text: impl Into<Cow<'a, str>> + 'a) -> widget::SelectableText<'a> {
    widget::selectable_text(text)
        .focus_stop(true)
        .size(design::text_caption())
        // Named, so that measuring it shapes the same glyphs.
        .font(cosmic::font::default())
        .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
        .width(Length::Fill)
        .class(cosmic::theme::Text::Custom(design::muted_text))
}

/// A notice's underlying reason, kept to a few lines so one long error chain
/// cannot crowd the rest of the notices out of the popup, the last fading
/// where there is more. It selects and copies as [`notice_detail`] does, and
/// Notices offers the rest of it: see [`notice_details`](super::notice_details).
pub(super) fn notice_surface_details<'a>(
    text: impl Into<Cow<'a, str>> + 'a,
) -> Element<'a, Message> {
    crate::ui_controls::FadeText::caption(text)
        // As `notice_detail_text` sets it, so neither moves a line.
        .line_height(cosmic::iced::widget::text::LineHeight::default())
        .font(cosmic::font::default())
        .selectable()
        .lines(NOTICE_DETAIL_LINES)
        .width(Length::Fill)
        .into()
}

/// How many lines [`notice_surface_details`] holds a reason to.
pub(super) const NOTICE_DETAIL_LINES: usize = 4;

/// Button styling for a control inside a `notice_surface`.
pub(super) fn notice_surface_button() -> cosmic::theme::Button {
    crate::ui_controls::button::secondary_class()
}

/// Button styling for a notice's lesser action: without a resting surface, so
/// it reads as the quieter choice.
pub(super) fn notice_surface_quiet_button() -> cosmic::theme::Button {
    crate::ui_controls::button::quiet_class()
}

pub(super) fn notice_surface_action<'a>(
    label: impl Into<std::borrow::Cow<'a, str>>,
    accessible_name: impl Into<std::borrow::Cow<'a, str>>,
    id: widget::Id,
    message: Message,
) -> Element<'a, Message> {
    widget::button::text(label)
        .id(id)
        .name(accessible_name)
        .class(notice_surface_button())
        .on_press(message)
        .into()
}

/// A notice's lesser action, as `notice_surface_action` without its surface.
pub(super) fn notice_surface_quiet_action<'a>(
    label: impl Into<std::borrow::Cow<'a, str>>,
    accessible_name: impl Into<std::borrow::Cow<'a, str>>,
    id: widget::Id,
    message: Message,
) -> Element<'a, Message> {
    widget::button::text(label)
        .id(id)
        .name(accessible_name)
        .class(notice_surface_quiet_button())
        .on_press(message)
        .into()
}

/// A notice's action that is busy while its work runs: it then shows
/// `busy_label` and can't be pressed again. It keeps the room of the wider
/// label throughout, so the notice's other controls stay where they are.
pub(super) fn notice_surface_busy_action<'a>(
    label: &'a str,
    busy_label: &'a str,
    busy: bool,
    accessible_name: &'a str,
    id: widget::Id,
    message: Message,
) -> Element<'a, Message> {
    crate::ui_controls::button::stock_instead(label, busy_label, busy)
        .id(id)
        .name(if busy { busy_label } else { accessible_name })
        .class(notice_surface_button())
        .on_press_maybe((!busy).then_some(message))
        .into()
}

/// The save-health notices: the writer lane's state, and the writes storage
/// refused, which the lane reports beside its state rather than as one.
/// `card_title` names the card a refused terminal identity belongs to.
pub(super) fn save_health_views<'a>(
    health: &'a SaveHealthState,
    card_title: impl Fn(CardId) -> Option<&'a str>,
    recovery: Option<Element<'a, Message>>,
    reopening: bool,
) -> Vec<Element<'a, Message>> {
    let path = health.database_path.as_deref().map_or_else(
        || "unavailable (the data directory could not be resolved)".to_owned(),
        |path| path.display().to_string(),
    );
    let refused = save_quarantine_view(health, &path, card_title, recovery);
    save_lane_view(health, path, reopening)
        .into_iter()
        .chain(refused)
        .collect()
}

/// One refused write as the save-health notice lists it.
pub(super) fn quarantined_write_line<'a>(
    write: &QuarantinedWrite,
    card_title: &impl Fn(CardId) -> Option<&'a str>,
) -> String {
    let subject = match &write.subject {
        WriteSubject::Workspace { card: None } => "Window layout and panes".to_owned(),
        WriteSubject::Workspace { card: Some(card) } => card_title(*card).map_or_else(
            || "Window layout and panes (one pane was refused)".to_owned(),
            |title| format!("Window layout and panes (pane “{title}” was refused)"),
        ),
        WriteSubject::Pane { card } => card_title(*card).map_or_else(
            || "Latest changes to a pane (its last saved state is kept)".to_owned(),
            |title| format!("Latest changes to pane “{title}” (its last saved state is kept)"),
        ),
        WriteSubject::CardIdentity {
            card,
            kind: ReplacedIdentity::Terminal,
        } => card_title(*card).map_or_else(
            || "A relaunched terminal".to_owned(),
            |title| format!("Relaunched terminal “{title}”"),
        ),
        WriteSubject::CardIdentity {
            card,
            kind: ReplacedIdentity::Chat,
        } => card_title(*card).map_or_else(
            || "A chat pane's new chat".to_owned(),
            |title| format!("New chat in “{title}”"),
        ),
        WriteSubject::Project { name, .. } => format!("Project “{name}”"),
        WriteSubject::Worktree { path, branch, .. } => match branch {
            Some(branch) => format!("Worktree {} ({branch})", path.display()),
            None => format!("Worktree {}", path.display()),
        },
    };
    let mut line = format!(
        "{subject} — {} · since {}",
        write.category.label(),
        unix_time_label(write.refused_at_unix_ms),
    );
    // Changing the card cannot supersede a refusal of the card
    // itself, so name the remedy the generic guidance only implies, and
    // what it costs.
    if matches!(
        write.subject,
        WriteSubject::CardIdentity { .. }
            | WriteSubject::Workspace { card: Some(_) }
            | WriteSubject::Pane { .. }
    ) {
        line.push_str(" · closing the pane clears this, without saving what was refused");
    }
    match write.held_back {
        0 => {}
        1 => line.push_str(" · 1 worktree waits on it"),
        count => line.push_str(&format!(" · {count} worktrees wait on it")),
    }
    // The rule is what to report; on its own line it stays apart from the
    // remedies above, and from the next write's subject below.
    line.push_str(&format!("\nRule: {}", write.check));
    line
}

pub(super) fn save_quarantine_view<'a>(
    health: &'a SaveHealthState,
    path: &str,
    card_title: impl Fn(CardId) -> Option<&'a str>,
    recovery: Option<Element<'a, Message>>,
) -> Option<Element<'a, Message>> {
    if health.quarantined.is_empty() {
        return None;
    }
    let title = match health.quarantined.len() {
        _ if health
            .quarantined
            .iter()
            .any(|write| write.subject.is_whole_window()) =>
        {
            "Changes in this window aren't being saved".to_owned()
        }
        1 => "A change can't be saved".to_owned(),
        count => format!("{count} changes can't be saved"),
    };
    let mut detail = health
        .quarantined
        .iter()
        .map(|write| quarantined_write_line(write, &card_title))
        .collect::<Vec<_>>();
    detail.push(format!("Database: {path}"));
    // An exhausted lane offers the one retry on its own notice; a retry
    // re-offers these writes too, so a second button would only repeat it.
    let lane_offers_retry = matches!(health.health, SessionSaveHealth::RetryExhausted { .. });
    // A requested retry keeps its button, busy, so the recovery action
    // beside it stays put and the button itself says the retry is under
    // way; with the retry on the lane's notice, this one says so.
    let guidance = quarantine_guidance(&health.quarantined);
    let guidance = if health.retry_requested && lane_offers_retry {
        format!("Retry requested. {guidance}").into()
    } else {
        std::borrow::Cow::Borrowed(guidance)
    };
    let action =
        ((health.offers_retry() || health.retry_requested) && !lane_offers_retry).then(|| {
            notice_surface_busy_action(
                "Retry save",
                "Retrying save…",
                health.retry_requested,
                "Try to save these changes again",
                widget::Id::new("session-save.retry"),
                Message::RetrySessionSave,
            )
        });
    let actions: Vec<_> = action.into_iter().chain(recovery).collect();
    let action = (!actions.is_empty()).then(|| {
        widget::row::with_children(actions)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .into()
    });
    let mut body = vec![
        notice_body(title),
        notice_detail(detail.join("\n")),
        notice_detail(guidance),
    ];
    // Keep the explanation readable in the bounded Notices popover. Multiple
    // actions alongside it would reserve almost the entire text width.
    if let Some(action) = action {
        body.push(action);
    }
    Some(notice_surface(
        NoticeSeverity::Error,
        widget::column::with_children(body)
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
        None,
    ))
}

pub(super) fn save_lane_view(
    health: &SaveHealthState,
    path: String,
    reopening: bool,
) -> Option<Element<'_, Message>> {
    let last_success = last_success_label(health.last_successful_flush_at_unix_ms);
    let (severity, title, detail, guidance, action): (
        _,
        String,
        String,
        Cow<'static, str>,
        Option<Element<'_, Message>>,
    ) = match &health.health {
        SessionSaveHealth::Healthy => return None,
        SessionSaveHealth::Retrying {
            category,
            first_failed_at_unix_ms,
            attempts,
        } => (
            NoticeSeverity::Warning,
            format!(
                "Changes in this window aren't being saved — {}",
                category.label()
            ),
            format!(
                "Database: {path}\nFirst failure: {} · Attempts: {attempts}\nLast saved: {last_success}",
                unix_time_label(*first_failed_at_unix_ms),
            ),
            match category {
                crate::session::SaveFailureCategory::DiskFull => {
                    "Free up some space. cagents keeps trying to save."
                }
                _ => "cagents keeps trying to save. Leave this window open until it has.",
            }
            .into(),
            None,
        ),
        SessionSaveHealth::RetryExhausted {
            category,
            first_failed_at_unix_ms,
            attempts,
        } => {
            // A requested retry keeps its button, busy, so the notice
            // doesn't jump while the writer works, and the button says
            // the retry is under way.
            let guidance = if category.clears_by_itself() {
                format!(
                    "{} cagents also keeps trying on its own.",
                    category.guidance()
                )
                .into()
            } else {
                category.guidance().into()
            };
            let action = Some(notice_surface_busy_action(
                "Retry save",
                "Retrying save…",
                health.retry_requested,
                "Try to save this window again",
                widget::Id::new("session-save.retry"),
                Message::RetrySessionSave,
            ));
            (
                NoticeSeverity::Error,
                format!(
                    "Changes in this window aren't being saved — {}",
                    category.label()
                ),
                format!(
                    "Database: {path}\nFirst failure: {} · Attempts: {attempts}\nLast saved: {last_success}",
                    unix_time_label(*first_failed_at_unix_ms),
                ),
                guidance,
                action,
            )
        }
        SessionSaveHealth::Recovered {
            recovered_at_unix_ms,
        } => (
            NoticeSeverity::Success,
            "Saving works again".to_owned(),
            format!(
                "Database: {path}\nRecovered: {}\nLast saved: {last_success}",
                unix_time_label(*recovered_at_unix_ms),
            ),
            "Changes are being saved again.".into(),
            Some(
                crate::ui_controls::icon_button(Icon::Close, "Dismiss")
                    .id(widget::Id::new("session-save.acknowledge-recovery"))
                    .name("Dismiss that saving works again")
                    .on_press(Message::AcknowledgeSessionRecovery)
                    .into(),
            ),
        ),
        SessionSaveHealth::WriterUnavailable => (
            NoticeSeverity::Error,
            "Changes in this window can't be saved".to_owned(),
            format!("Database: {path}\nLast saved: {last_success}"),
            "Copy anything you haven't sent or saved before reopening. Your chats and terminals keep running."
                .into(),
            Some(notice_surface_busy_action(
                "Reopen window",
                "Reopening…",
                reopening,
                "Reopen this window",
                widget::Id::new("session-save.reopen"),
                Message::ReopenWindow,
            )),
        ),
    };
    Some(notice_surface(
        severity,
        widget::column::with_children(vec![
            notice_body(title),
            notice_detail(detail),
            notice_detail(guidance),
        ])
        .spacing(space::XS)
        .width(Length::Fill)
        .into(),
        action,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cosmic::iced::Size;
    use cosmic::iced::advanced::{layout, widget::Tree};

    fn lay_out(mut element: Element<'_, Message>, width: f32) -> layout::Node {
        let renderer = crate::app::tests::headless_renderer();
        let mut tree = Tree::new(&element);
        element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 2000.0)),
        )
    }

    /// On narrow panes, a notice surface with wide actions stacks the action
    /// beneath the body so the body stays legible; on wide panes and in the
    /// bounded Notices popover with a compact Dismiss button, actions remain
    /// inline beside the body.
    #[test]
    fn narrow_notice_surface_stacks_wide_action_and_keeps_inline_when_wide() {
        let wide_action_notice = || {
            let actions = vec![
                notice_surface_quiet_action(
                    "Scheduled",
                    "Show what is scheduled",
                    widget::Id::new("test.notice.scheduled"),
                    Message::DismissAllNotices,
                ),
                notice_surface_action(
                    "Check and continue",
                    "Check and continue",
                    widget::Id::new("test.notice.continue"),
                    Message::DismissAllNotices,
                ),
            ];
            notice_surface(
                NoticeSeverity::Warning,
                notice_body(
                    "Stopped 2m ago. Some of its work may have finished first, so check what it did before relying on it.",
                ),
                Some(
                    widget::row::with_children(actions)
                        .spacing(space::XS)
                        .align_y(Alignment::Center)
                        .wrap()
                        .into(),
                ),
            )
        };

        // Narrow 260px pane: action stacks beneath the body, aligned with it,
        // and stays within the available width without crushing the body.
        let narrow = lay_out(wide_action_notice(), 260.0);
        let [narrow_icon, narrow_main] = narrow.children()[0].children() else {
            panic!("expected icon and labeled_controls: {narrow:?}");
        };
        let [narrow_body, narrow_action] = narrow_main.children() else {
            panic!("expected body and action: {narrow_main:?}");
        };
        let narrow_body = narrow_body.bounds();
        let narrow_action = narrow_action.bounds();
        assert!(
            narrow_body.width >= 180.0 && narrow_body.height > 0.0,
            "body must stay legible at 260px: {narrow_body:?}"
        );
        assert!(
            narrow_action.y >= narrow_body.y + narrow_body.height,
            "action must stack beneath body: body={narrow_body:?}, action={narrow_action:?}"
        );
        assert_eq!(narrow_action.x, 0.0);
        assert!(
            narrow_action.x + narrow_action.width <= narrow_main.bounds().width + 0.5,
            "stacked action must stay within notice width: {narrow_action:?} in {:?}",
            narrow_main.bounds()
        );
        assert!(
            (narrow_icon.bounds().center_y() - narrow_main.bounds().center_y()).abs() < 0.5,
            "icon remains vertically centered beside content"
        );

        // Wide 600px pane: body and action stay inline on one row.
        let wide = lay_out(wide_action_notice(), 600.0);
        let [_, wide_main] = wide.children()[0].children() else {
            panic!("expected icon and labeled_controls: {wide:?}");
        };
        let [wide_body, wide_action] = wide_main.children() else {
            panic!("expected body and action: {wide_main:?}");
        };
        let wide_body = wide_body.bounds();
        let wide_action = wide_action.bounds();
        assert!(
            wide_body.width >= NOTICE_MIN_BODY_WIDTH && wide_body.height > 0.0,
            "{wide_body:?}"
        );
        assert!(
            wide_action.x >= wide_body.x + wide_body.width,
            "action sits beside body when wide: body={wide_body:?}, action={wide_action:?}"
        );
        assert!(
            (wide_body.center_y() - wide_action.center_y()).abs() < 0.5,
            "inline body and action stay vertically centered: body={wide_body:?}, action={wide_action:?}"
        );

        // Multi-line notice with Dismiss inside the 408px Notices popover keeps
        // Dismiss inline on the right (does not stack_if_shorter).
        let popover_notice = notice_surface(
            NoticeSeverity::Error,
            widget::column::with_children(vec![
                notice_body("Couldn't reopen the conversation."),
                notice_surface_details(
                    "The background service refused to reopen the conversation because its saved record names a worktree that is no longer there.",
                ),
            ])
            .spacing(space::XS)
            .width(Length::Fill)
            .into(),
            Some(notice_surface_quiet_action(
                "Dismiss",
                "Dismiss notice",
                widget::Id::new("test.notice.dismiss"),
                Message::DismissAllNotices,
            )),
        );
        let popover = lay_out(popover_notice, 380.0);
        let [_, popover_main] = popover.children()[0].children() else {
            panic!("expected icon and labeled_controls: {popover:?}");
        };
        let [popover_body, popover_dismiss] = popover_main.children() else {
            panic!("expected body and dismiss: {popover_main:?}");
        };
        let popover_body = popover_body.bounds();
        let popover_dismiss = popover_dismiss.bounds();
        assert!(
            popover_body.width >= NOTICE_MIN_BODY_WIDTH,
            "{popover_body:?}"
        );
        assert!(
            popover_dismiss.x >= popover_body.x + popover_body.width,
            "Dismiss stays inline beside multi-line notice in popover: body={popover_body:?}, dismiss={popover_dismiss:?}"
        );
    }

    #[test]
    fn writer_unavailable_notice_offers_reopen_window_action() {
        let state = SaveHealthState::writer_unavailable(Some(PathBuf::from("/tmp/session.db")));
        let view = save_lane_view(&state, "/tmp/session.db".to_owned(), false)
            .expect("writer unavailable notice");
        let message = dialog_ui::tests::enter_control(view, widget::Id::new("session-save.reopen"));
        assert!(matches!(message, Message::ReopenWindow), "{message:?}");

        let mut view = save_lane_view(&state, "/tmp/session.db".to_owned(), false)
            .expect("writer unavailable notice");
        let texts = chat_ui::test_support::texts(&mut view, Size::new(500.0, 400.0));
        assert!(
            texts.iter().any(|text| text == "Reopen window"),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("restart cagents")),
            "guidance must not tell the user to manually restart: {texts:?}"
        );
    }
}
