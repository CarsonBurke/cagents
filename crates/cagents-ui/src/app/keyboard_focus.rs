//! Keyboard navigation, shortcut dispatch, and pane focus handoff for [`Cagents`].

use super::*;
use crate::repository_widget::text_editor::{HistoryCommand, history_chord};
use cosmic::app::Task;
use cosmic::iced::{keyboard, widget};

/// Main-window keyboard focus handoff, hover-focus anchor, held-key repeat
/// filtering, and latest-input trace owned by [`Cagents`].
#[derive(Default)]
pub(super) struct State {
    /// A focused chat pane whose message input was not drawn when the pane
    /// was focused, which takes the keyboard once it is; see
    /// [`Cagents::focus_pane_keyboard`].
    pub(super) keyboard_owed: Option<CardId>,
    /// The hand-overs of the keyboard to the pane last given it, which end if
    /// another pane is given it; see [`Cagents::hand_over_to_pane`].
    hand_overs: HandOvers,
    /// Whether a surface, such as an account popover or a dialog,
    /// has just answered an Escape on its own, so the key reaching the
    /// window after is spent rather than answered a second time.
    pub(super) escape_answered: bool,
    /// The key last pressed and the surface that acted on it, so the
    /// window's own handlers refuse the repeats of a press that reached
    /// another surface; see [`held_key`].
    pub(super) held_key: held_key::HeldKey,
    /// The pane focus-follows-mouse gave focus to, and the pane the person
    /// last clicked or typed in before it; see [`Cagents::placement_anchor`].
    pub(super) hover_focus: Option<HoverFocus>,
    /// The comparison last opened from the source control panel with the
    /// keyboard, or from an edit card in a chat; see
    /// [`Cagents::return_to_review_row`].
    pub(super) reviewed: Option<Reviewed>,
    /// The agent panes last in front, the latest first: the status bar goes
    /// on naming the account of the last one while a file or a page is; see
    /// [`Cagents::note_agent_in_front`].
    pub(super) recent_agents: Vec<CardId>,
    /// The main window's latest input, whichever widget or overlay took it;
    /// hover activation reads it. See [`crate::input_trace`].
    pub(super) input_trace: crate::input_trace::InputTrace,
    /// The pane whose commit box takes the keyboard once its changes are
    /// read, and since when; see [`Cagents::commit_box_due`].
    pub(super) commit_box: Option<(CardId, Instant)>,
    /// The edited file opened once its worktree's changes are read; see
    /// [`Cagents::held_edit_due`].
    pub(super) held_edit: Option<chat_ui::HeldEdit>,
    /// The pane in front when the palette or a rename opened over the window;
    /// see [`Cagents::leave_window_overlay`].
    overlay_pane: Option<CardId>,
    /// The pane whose tab had the keyboard then only because it waited there;
    /// see [`Landing`].
    overlay_landing: Option<CardId>,
    /// Where the keyboard goes back to once the dialogs have closed, if the
    /// control that had it went as they opened: the opener of the menu an
    /// item of which asked for the dialog, or what the palette opened over.
    dialog_opener: Option<widget::Id>,
    /// Set while what is shown follows from something other than a choice made
    /// here; see [`Cagents::unasked`].
    unasked: Option<Unasked>,
    /// The pane in front that takes the keyboard once it is in view, and only
    /// if nothing has it then: nobody asked for the pane.
    pub(super) arriving: Option<(CardId, Unasked)>,
    /// See [`Landing`].
    landing: Option<Landing>,
    /// The pane whose tab the last key found the keyboard waiting on, if that
    /// key went elsewhere and ended the wait.
    left_landing: Option<CardId>,
    /// How many landings there have been, which tells one from the next.
    landings: u64,
    /// The pane in front that this window has moved away or is closing, until
    /// the strip lets it go. What comes to the front then was asked for.
    pub(super) moved_away: Option<CardId>,
    /// The pane in front last taken away elsewhere, if it was a terminal. Its
    /// record can go before anything takes its place.
    gone_terminal: Option<CardId>,
    /// The terminal in front that takes what is typed.
    shell: Option<CardId>,
    /// See [`EndedShell`].
    ended_shell: Option<EndedShell>,
    /// See [`super::pane_follow::ReadAhead`].
    pub(super) read_ahead: Option<super::pane_follow::ReadAhead>,
    /// Terminals whose connection was lost for good, until each is attached
    /// again; see [`Landing`].
    pub(super) lost_terminals: HashSet<CardId>,
    /// Since when the strip opened here has had no pane yet. The first one to
    /// arrive was asked for with it, unless something was pressed since.
    pub(super) awaiting_pane: Option<Instant>,
}

/// A change to what is shown that nobody asked for here.
#[derive(Clone, Copy)]
pub(super) struct Unasked {
    /// The pane in front before it.
    pub(super) front: Option<CardId>,
}

/// The pane that took the place of the one in front with nobody asking for it.
/// Someone may be typing still, for the pane that has gone. Its tab has the
/// keyboard, and what is typed goes nowhere until they pause: in the pane it
/// would join another draft, run in a terminal, or send with the next Enter.
/// Letters lost are typed again; a message sent to the wrong chat isn't undone.
///
/// After the pause the pane's own control has the keyboard, as it would have
/// had if the pane had been asked for. Going to a pane ends the wait at once.
///
/// The pane that went can have been the only one in its strip. Until another
/// comes to the front, as when the emptied channel goes too, what is typed is
/// kept from the window, and the wait goes on over the pane that comes.
///
/// A terminal whose connection is lost for good is attached again in the same
/// pane. The keyboard waits there too, for as long as that takes and until the
/// typing pauses once it is back: the rest of a command must not run without
/// its beginning, nor Enter alone run what arrived of it.
struct Landing {
    id: u64,
    /// `None` where no pane took its place at once: whichever is in front.
    card: Option<CardId>,
    until: Instant,
    /// Whether the person was told where their typing went.
    told: bool,
    /// Whether the pane that went was a terminal, which keeps chords from the
    /// window that the pane in its place leaves to it.
    from_terminal: bool,
    /// Whether the pane that went is this one, whose terminal is on its way
    /// back.
    returns: bool,
}

/// A terminal in front that stopped taking what is typed, with nobody here
/// closing it. A chord typed for its shell isn't the window's until a moment
/// after the end, or something is pressed: where the shell had Ctrl+W, the
/// window closes the pane, and then the next one. Typing doesn't make the
/// moment longer, so that pressing Ctrl+W again and again closes the pane.
#[derive(Clone, Copy)]
struct EndedShell {
    card: CardId,
    until: Instant,
}

/// What ends a [`Landing`], or keeps it waiting.
#[derive(Clone, Debug)]
pub enum LandingEvent {
    /// A key on the tab the keyboard waits on, meant for the pane that went.
    Typed(CardId),
    /// Such a key where no pane took that one's place at once.
    TypedAhead,
    /// A control elsewhere has the keyboard and keeps it, so nothing typed was
    /// for the pane that went.
    HeldElsewhere(u64),
    /// A press of the pointer's or a finger's. Whoever has it in hand has seen
    /// what is in front.
    Pressed,
    /// The time without typing may be over.
    Paused(u64),
}

/// What a key does while the keyboard waits on a tab; see [`Landing`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum LandingKey {
    /// It was meant for the pane that went: text, a key that edits or moves
    /// through it, or a command for the pane itself.
    Typed,
    /// It goes somewhere on purpose, which ends the wait.
    Leaves,
    /// It has nothing to do with a pane, as a modifier alone.
    Aside,
}

/// Whether `command` acts on what the pane in front shows, or on that pane,
/// rather than leading somewhere else.
const fn acts_on_pane(command: workspace_widget::GlobalShortcut) -> bool {
    use workspace_widget::GlobalShortcut as Command;
    matches!(
        command,
        Command::RenamePane
            | Command::CloseFocusedCard
            | Command::ChatAccount
            | Command::ChatModel
            | Command::ChatPermissions
            | Command::Dictate
            | Command::EndChat
            | Command::ToggleInspector
            | Command::MovePaneLeft
            | Command::MovePaneRight
            | Command::ClonePane
            | Command::CyclePaneWidth
            | Command::FindInPane
            | Command::AssignSlot1
            | Command::AssignSlot2
            | Command::AssignSlot3
            | Command::AssignSlot4
            | Command::AssignSlot5
            | Command::AssignSlot6
            | Command::AssignSlot7
            | Command::AssignSlot8
            | Command::AssignSlot9
            | Command::ReviewToggleViewed
            | Command::ReviewNextFile
            | Command::ReviewPreviousFile
            | Command::ReviewNextUnviewed
            | Command::ReviewNextChange
            | Command::ReviewPreviousChange
            | Command::ReviewNextPullRequest
            | Command::ReviewPreviousPullRequest
            | Command::ToggleTabFocus
            | Command::GoBack
            | Command::GoForward
            | Command::GoToLine
    )
}

/// Whether `command` changes the window around the panes and nothing else.
const fn acts_on_window(command: workspace_widget::GlobalShortcut) -> bool {
    use workspace_widget::GlobalShortcut as Command;
    matches!(
        command,
        Command::ToggleProjects
            | Command::FilterAttention
            | Command::ToggleCheckouts
            | Command::ToggleAllInspectors
            | Command::FitPanes
    )
}

/// Asks after `wait` whether the typing has paused. A test says so itself, with
/// [`Cagents::pause_typing`], and can run its tasks to their end meanwhile.
fn typing_pause(landing: u64, wait: Duration) -> Task<Message> {
    if cfg!(test) {
        return Task::none();
    }
    cosmic::task::future(async move {
        tokio::time::sleep(wait).await;
        Message::Landing(LandingEvent::Paused(landing))
    })
}

/// How long nothing is typed for the typing to have ended.
#[cfg(not(test))]
const TYPING_PAUSE: Duration = Duration::from_secs(1);
#[cfg(test)]
const TYPING_PAUSE: Duration = Duration::from_secs(60);

/// How many hand-overs to one pane are kept to end. One that ran long ago
/// has nothing left to end, and few can be waiting at once.
const KEPT_HAND_OVERS: usize = 8;

/// The hand-overs of the keyboard to one pane, some of which may still be
/// waiting to run.
#[derive(Default)]
struct HandOvers {
    card: Option<CardId>,
    tasks: VecDeque<iced::task::Handle>,
}

/// A file's comparison and the pane whose inspector or transcript it was
/// opened from. It says nothing about the pane once that shows something else.
pub(super) struct Reviewed {
    pub(super) card: CardId,
    /// The file it was opened for and those stepped to from it, the last one
    /// last: going back shows any of them again.
    pub(super) paths: Vec<RepoPath>,
    pub(super) opener: CardId,
    /// The edit card in the chat `opener` it was opened from.
    pub(super) edit: Option<ReviewedEdit>,
}

/// The edit card a comparison was opened from.
pub(super) struct ReviewedEdit {
    /// The card's file, which stepping to other files leaves behind.
    pub(super) path: RepoPath,
    pub(super) opened: chat_ui::OpenedEdit,
    /// How many places the pane had to go back to when its reader stepped on
    /// from that file. With more, they have come to it again since.
    pub(super) places: Option<usize>,
}

impl State {
    #[cfg(test)]
    pub(super) fn take_escape_answered(&mut self) -> bool {
        std::mem::take(&mut self.escape_answered)
    }

    #[cfg(test)]
    pub(super) fn clear_card_references(&mut self, card: CardId) {
        if self.keyboard_owed == Some(card) {
            self.keyboard_owed = None;
        }
        if let Some(hover) = &mut self.hover_focus {
            if hover.card == card {
                self.hover_focus = None;
            } else if hover.explicit == Some(card) {
                hover.explicit = None;
            }
        }
    }
}

/// Whether `command` opens a pane beside the focused one, or the palette,
/// from which one can be opened. Its shortcut chooses the focused pane, even
/// one that only the pointer focused.
fn opens_beside_focused(command: workspace_widget::GlobalShortcut) -> bool {
    use workspace_widget::GlobalShortcut;
    matches!(
        command,
        GlobalShortcut::NewThread
            | GlobalShortcut::NewTerminal
            | GlobalShortcut::NewEditor
            | GlobalShortcut::ReopenPane
            | GlobalShortcut::OpenSettings
            | GlobalShortcut::OpenWorktrees
            | GlobalShortcut::OpenCandidates
            | GlobalShortcut::CommandPalette
            | GlobalShortcut::RunSavedCommand
    )
}

impl Cagents {
    /// What Tab does in the file editors, and the chord that switches it.
    pub(super) fn tab_focus(&self) -> repository_widget::TabFocus<'_> {
        repository_widget::TabFocus {
            moves: self.tab_moves_focus,
            toggle: workspace_widget::shortcut_keys(
                workspace_widget::GlobalShortcut::ToggleTabFocus,
                &self.settings.keyboard_shortcuts,
            )
            .first()
            .map(String::as_str),
        }
    }

    /// Switches whether Tab moves focus out of the file editors rather than
    /// indenting. Every editor reads it as it is drawn, and the keyboard
    /// stays where it is.
    pub(super) fn toggle_tab_focus(&mut self) -> Task<Message> {
        self.tab_moves_focus = !self.tab_moves_focus;
        Task::none()
    }

    /// The id of the column title button.
    ///
    /// A terminal surface owns `card_focus_id` for as long as it is mounted.
    /// Chat keeps the title id rather than taking that focus id on the frame
    /// the surface unmounts. The runtime restores named widget state by id
    /// before it looks at the widget type, so the title button would draw the
    /// terminal's state and abort (`Downcast widget state`).
    pub(super) fn card_header_widget_id(&self, card: CardId) -> widget::Id {
        let title = matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Terminal(_) | CardKind::Chat(_))
        );
        if let Some(chrome) = self.card_chrome.get(&card) {
            if title {
                chrome.title_id.clone()
            } else {
                chrome.focus_id.clone()
            }
        } else if title {
            card_control_id(card, "title")
        } else {
            workspace_widget::card_focus_id(card)
        }
    }

    /// The card whose composer a shortcut or a menu key acts on.
    pub(super) fn composing_card(&self) -> Option<CardId> {
        self.quick_chat
            .shown_card()
            .or_else(|| self.page_box_written())
            .or_else(|| self.workspace.focused())
    }

    /// Whether something over the window keeps input from `card`'s composer.
    pub(super) fn composer_covered(&self, card: CardId) -> bool {
        if self.quick_chat.shown_card() == Some(card) {
            self.inputs_blocked_over_quick_chat()
        } else {
            self.workspace_inputs_blocked()
        }
    }

    /// Whether `card` is where the keyboard belongs: the focused pane, in the
    /// widget tree, with nothing over the workspace taking input instead.
    ///
    /// Work that finishes behind the user's back - a terminal starting, a
    /// chat attaching - asks this before focusing its own control. A focus
    /// operation unfocuses every widget that is not its target, so one issued
    /// for a pane that is not in use takes the keyboard from the one that is.
    pub(super) fn card_holds_keyboard(&self, card: CardId) -> bool {
        if let Some(shown) = self.quick_chat.shown_card() {
            return shown == card && !self.inputs_blocked_over_quick_chat();
        }
        if let Some(written) = self.page_box_written() {
            return written == card && !self.pane_content_inputs_blocked(card);
        }
        self.workspace.focused() == Some(card)
            && self
                .workspace
                .visibility(card)
                .is_some_and(VisibilityClass::is_mounted)
            && !self.pane_content_inputs_blocked(card)
    }

    pub(super) fn handoff_pane_keyboard(
        &self,
        card: CardId,
        previous: widget::Id,
    ) -> Task<Message> {
        if !self.card_holds_keyboard(card) || self.landed_on(card) {
            return Task::none();
        }
        workspace_widget::handoff_focus(previous, self.card_keyboard_focus(card))
            .map(cosmic::Action::App)
    }

    pub(super) fn restore_repository_editor_focus(&mut self) -> Task<Message> {
        let Some(card) = self
            .workspace
            .focused()
            .filter(|card| self.card_holds_keyboard(*card))
        else {
            return Task::none();
        };
        // The file waits for the typing to pause, and is given it then.
        if self.landed_on(card) {
            return Task::none();
        }
        let placeholder = self.card_header_widget_id(card);
        let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        runtime
            .take_restored_editor_focus(card)
            .map_or_else(Task::none, |target| {
                workspace_widget::focus_after_loading(placeholder, target).map(cosmic::Action::App)
            })
    }

    /// Whether `card` is a chat pane that owes its message input the keyboard
    /// once that input is drawn.
    pub(super) fn owes_chat_input(&self, card: CardId) -> bool {
        self.is_chat_card(card) && !self.chat_input_drawn(card)
    }

    pub(super) fn is_chat_card(&self, card: CardId) -> bool {
        matches!(
            self.card_state(card).map(|state| &state.kind),
            Some(CardKind::Chat(_))
        )
    }

    /// `focus`, which gives pane `card` the keyboard, in place of any earlier
    /// hand-over to another pane that hasn't run yet.
    ///
    /// One update can hand the keyboard over more than once: resuming a chat
    /// into another channel enters the channel, which focuses the pane last in
    /// front there, and then focuses the chat. The tasks of a batch run in no
    /// set order, so the pane left behind could otherwise be the one that ends
    /// up with the keyboard.
    fn hand_over_to_pane(&mut self, card: CardId, focus: Task<Message>) -> Task<Message> {
        if focus.units() == 0 {
            return focus;
        }
        let hand_overs = &mut self.input_focus.hand_overs;
        if hand_overs.card != Some(card) {
            hand_overs.card = Some(card);
            for earlier in hand_overs.tasks.drain(..) {
                earlier.abort();
            }
        }
        // Not awaited through a future, which would run after what else its
        // batch focuses, such as a field in the pane.
        let (focus, handle) = focus.abortable();
        hand_overs.tasks.push_back(handle);
        if hand_overs.tasks.len() > KEPT_HAND_OVERS {
            hand_overs.tasks.pop_front();
        }
        focus
    }

    /// Runs `change`, which shows a channel, worktree or pane that nobody asked
    /// for just now, as when a project has been read, a worktree's deletion is
    /// done or another window removed a channel. A control that has the
    /// keyboard keeps it, whichever pane ends up in front: what is being typed
    /// in the sidebar must not go on in a chat. The pane in front has it only
    /// where nothing in the window does, as when the pane that had it is gone,
    /// and then on its tab if it took that pane's place; see [`Landing`].
    pub(super) fn unasked(
        &mut self,
        change: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        self.unasked_after(self.workspace.focused(), change)
    }

    /// As [`Self::unasked`], where `change` goes with `card`, the pane in front
    /// already, to where it is now. It may have another id there. What is typed
    /// goes on in it.
    pub(super) fn follow_unasked(
        &mut self,
        card: CardId,
        change: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        self.input_focus.landing = None;
        self.unasked_after(Some(card), change)
    }

    /// As [`Self::unasked`], where `front` was the pane in front before.
    pub(super) fn unasked_after(
        &mut self,
        front: Option<CardId>,
        change: impl FnOnce(&mut Self) -> Task<Message>,
    ) -> Task<Message> {
        let outer = self.input_focus.unasked;
        self.input_focus.unasked = Some(outer.unwrap_or(Unasked { front }));
        let task = change(self);
        self.input_focus.unasked = outer;
        task
    }

    /// The change being made, if nobody asked for it; see [`Self::unasked`].
    pub(super) fn shows_unasked(&self) -> Option<Unasked> {
        self.input_focus.unasked
    }

    /// Whether the keyboard waits on the tab of `card`; see [`Landing`].
    pub(super) fn landed_on(&self, card: CardId) -> bool {
        self.typing_waits(Some(card))
    }

    /// Whether what is typed may be for a pane that has gone, with `front` in
    /// front now; see [`Landing`].
    pub(super) fn typing_waits(&self, front: Option<CardId>) -> bool {
        self.input_focus.landing.as_ref().is_some_and(|landing| {
            (landing.card.is_none() || landing.card == front)
                && (Instant::now() < landing.until || self.returning(landing))
        })
    }

    /// Whether the terminal that `landing` waits for isn't there yet.
    fn returning(&self, landing: &Landing) -> bool {
        landing.returns && landing.card.is_some_and(|card| self.awaits_terminal(card))
    }

    /// Whether the lost terminal of `card` is being attached again.
    fn awaits_terminal(&self, card: CardId) -> bool {
        self.input_focus.lost_terminals.contains(&card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Loading))
    }

    /// Notes that `card` lost the connection to its terminal for good, whether
    /// or not it is attached again at once.
    pub(super) fn note_terminal_lost(&mut self, card: CardId) {
        self.input_focus.lost_terminals.insert(card);
    }

    /// Has what is typed in `card`, whose terminal is about to be attached
    /// again, wait until it is and the typing pauses; see [`Landing`]. `told`
    /// is whether the person knows that what they type isn't kept.
    pub(super) fn wait_for_terminal(&mut self, card: CardId, told: bool) -> Task<Message> {
        self.note_terminal_lost(card);
        self.hold_typing_in(card, told)
    }

    /// Has the typing in `card` pause before it goes to its terminal, attached
    /// again now, as nobody saw what they typed at until then: also where they
    /// had it attached with the same Enter. `anew` is whether they asked for
    /// another shell, which has nothing of it.
    pub(super) fn terminal_returned(&mut self, card: CardId, anew: bool) -> Task<Message> {
        if !self.input_focus.lost_terminals.remove(&card) || anew {
            return Task::none();
        }
        if let Some(landing) = &mut self.input_focus.landing
            && landing.returns
            && landing.card == Some(card)
        {
            let now = Instant::now();
            // Whoever paused as asked is told again if they type too soon.
            landing.told &= now < landing.until;
            // The question that is out finds the later end.
            landing.until = now + TYPING_PAUSE;
            return Task::none();
        }
        self.hold_typing_in(card, false)
    }

    fn hold_typing_in(&mut self, card: CardId, told: bool) -> Task<Message> {
        if self.workspace.focused() != Some(card) {
            return Task::none();
        }
        let paused = self.land_on(Some(card), card);
        if let Some(landing) = &mut self.input_focus.landing {
            landing.told |= told;
        }
        Task::batch([self.focus_pane_keyboard_on_activation(), paused])
    }

    /// Whether the pane that went left none in front; see [`Landing`].
    pub(super) fn waits_for_a_pane(&self) -> bool {
        self.input_focus
            .landing
            .as_ref()
            .is_some_and(|landing| landing.card.is_none() && Instant::now() < landing.until)
    }

    /// Whether a press would end anything that waits for the typing to pause;
    /// see [`Landing`] and [`EndedShell`].
    pub(super) fn has_landing(&self) -> bool {
        self.input_focus.landing.is_some() || self.shell_just_ended()
    }

    /// Ends the wait of a [`Landing`]: something outside the window, such as a
    /// notification, was asked to show a pane, so what is typed next is for it.
    pub(super) fn asked_from_outside(&mut self) {
        self.input_focus.landing = None;
    }

    /// Notes what `card`, about to be taken out of the strip by another window
    /// or the daemon, can't be asked once it has gone.
    pub(super) fn note_front_going(&mut self, card: CardId) {
        if self.workspace.focused() != Some(card) {
            return;
        }
        if self.closing_as_asked(card) {
            self.input_focus.moved_away = Some(card);
        }
        self.input_focus.gone_terminal = self.is_terminal_card(card).then_some(card);
    }

    /// Notes whether the terminal in front has just ended; see [`EndedShell`].
    /// Asked once each update has done everything else.
    pub(super) fn note_shell(&mut self) {
        let front = self.workspace.focused();
        let shell = front.filter(|card| {
            matches!(self.cards.get(card), Some(CardRuntime::Terminal(_)))
                && self.terminal_takes_input(*card)
        });
        let before = std::mem::replace(&mut self.input_focus.shell, shell);
        if shell.is_none()
            && let Some(card) = before
            && front == before
            && !self.pane_close_owned(card)
        {
            self.input_focus.ended_shell = Some(EndedShell {
                card,
                until: Instant::now() + TYPING_PAUSE,
            });
        }
    }

    /// Whether the pane in front is a terminal whose shell what is typed may
    /// still be for; see [`EndedShell`].
    pub(super) fn shell_just_ended(&self) -> bool {
        self.input_focus.ended_shell.is_some_and(|ended| {
            self.workspace.focused() == Some(ended.card) && Instant::now() < ended.until
        })
    }

    /// Has what is typed wait for a pane to take the place of `lost`, which
    /// left none in front; see [`Landing`].
    pub(super) fn wait_for_a_pane(&mut self, lost: CardId) -> Task<Message> {
        let paused = self.land_on(None, lost);
        let held = Message::Landing(LandingEvent::HeldElsewhere(self.input_focus.landings));
        // No control has this id: it only asks whether another is in use.
        let asked = workspace_widget::focus_if_unheld_or(widget::Id::unique(), Some(held))
            .map(cosmic::Action::App);
        Task::batch([asked, paused])
    }

    /// Answers the keys typed for a pane that left none in front, ahead of
    /// every control: with the keyboard on none, Tab would lead to the first
    /// in the window and Enter press it. See [`Landing`].
    pub(super) fn keys_without_a_pane(&self) -> impl Fn(&keyboard::Event) -> Option<Message> + '_ {
        let waits = self.waits_for_a_pane() && !self.panes_covered();
        move |event| {
            (waits && self.landing_key(event).1 == LandingKey::Typed)
                .then_some(Message::Landing(LandingEvent::TypedAhead))
        }
    }

    /// Whether what is open over the panes has the keys.
    fn panes_covered(&self) -> bool {
        self.workspace_inputs_blocked() || self.chrome_ui.workspace_preview.is_some()
    }

    /// Has the keyboard wait on the tab of `card`, which took the place of
    /// `lost`, or on no control while none has; see [`Landing`].
    fn land_on(&mut self, card: Option<CardId>, lost: CardId) -> Task<Message> {
        let was_terminal =
            self.input_focus.gone_terminal == Some(lost) || self.is_terminal_card(lost);
        let state = &mut self.input_focus;
        // Typing that outlasts two panes is for the first, and is told of once.
        let earlier = state
            .landing
            .take()
            .filter(|landing| Instant::now() < landing.until);
        let (told, from_terminal) = earlier.map_or((false, was_terminal), |landing| {
            (landing.told, landing.from_terminal)
        });
        state.landings += 1;
        let id = state.landings;
        state.landing = Some(Landing {
            id,
            card,
            until: Instant::now() + TYPING_PAUSE,
            told,
            from_terminal,
            returns: card == Some(lost),
        });
        typing_pause(id, TYPING_PAUSE)
    }

    /// Whether `card`, in front if `focused`, is given the keys that no control
    /// has the keyboard for. A terminal and a page take them wherever native
    /// focus is, so each asks here: not behind a dialog, where a shell would
    /// run what was typed at it, nor while the typing may be for a pane that
    /// has gone; see [`Landing`].
    pub(super) fn pane_takes_keys(&self, card: CardId, focused: bool) -> bool {
        focused
            && self.refresh_ui.focused
            && !self.pane_content_inputs_blocked(card)
            && !self.landed_on(card)
    }

    /// The offered shortcut `event` presses in the pane in front, held down or
    /// not, and what the press does while the keyboard waits on that pane's
    /// tab. A chord that a lost terminal would have had was meant for it,
    /// whatever it does here.
    fn landing_key(
        &self,
        event: &keyboard::Event,
    ) -> (Option<workspace_widget::GlobalShortcut>, LandingKey) {
        let keyboard::Event::KeyPressed {
            key,
            modifiers,
            text,
            ..
        } = event
        else {
            return (None, LandingKey::Aside);
        };
        if key_filter::modifier_key(key) || (*key == keyboard::Key::Unidentified && text.is_none())
        {
            return (None, LandingKey::Aside);
        }
        let pressed_in = |pane| {
            workspace_widget::pressed_shortcut(event, &self.settings.keyboard_shortcuts, pane)
                .filter(|command| !self.withheld_shortcuts().contains(*command))
        };
        let taken = pressed_in(self.pressed_pane(event));
        // A terminal can take long to come back. Once the typing has paused, a
        // command for its pane is meant, as to close it, and so is a key that
        // leads out of it.
        let paused = self
            .input_focus
            .landing
            .as_ref()
            .is_some_and(|landing| landing.returns && Instant::now() >= landing.until);
        if paused {
            use keyboard::{Key, key::Named};
            match key {
                Key::Named(Named::Tab) => return (taken, LandingKey::Leaves),
                Key::Named(Named::Escape) => return (taken, LandingKey::Aside),
                _ if taken.is_some_and(acts_on_pane) => return (taken, LandingKey::Aside),
                _ => {}
            }
        }
        let from_terminal = self
            .input_focus
            .landing
            .as_ref()
            .is_some_and(|landing| landing.from_terminal);
        let command = if from_terminal {
            pressed_in(workspace_widget::FocusedPane::Terminal {
                keeps_shell_keys: self.settings.terminal_keeps_shell_keys,
            })
        } else {
            taken
        };
        let does = match command {
            Some(command) if acts_on_pane(command) => LandingKey::Typed,
            Some(command) if acts_on_window(command) => LandingKey::Aside,
            Some(_) => LandingKey::Leaves,
            None if crate::tab_history::is_chord(key, *modifiers) => LandingKey::Leaves,
            None => LandingKey::Typed,
        };
        (taken, does)
    }

    /// Whether `event`, on the tab of `card`, was meant for the pane that went;
    /// see [`Landing`].
    pub(super) fn typed_at_landing(&self, card: CardId, event: &keyboard::Event) -> bool {
        self.landed_on(card) && self.landing_key(event).1 == LandingKey::Typed
    }

    /// Answers a key meant for a pane that has gone, ahead of everything the
    /// pane in its place does with keys: `None` leaves it to them.
    fn landing_key_event(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<(Task<Message>, Projection)> {
        self.input_focus.left_landing = None;
        let front = self.workspace.focused();
        if !self.typing_waits(front) || self.panes_covered() {
            return None;
        }
        match self.landing_key(event) {
            // The tab took it and has said so. A shortcut is taken for the
            // window before the tab hears of it, and is told of here.
            (None, LandingKey::Typed) if captured => Some((Task::none(), Projection::Unchanged)),
            (_, LandingKey::Typed) => {
                self.types_past_landing(front);
                Some((Task::none(), Projection::Full))
            }
            (_, LandingKey::Leaves) => {
                self.input_focus.landing = None;
                self.input_focus.left_landing = front;
                None
            }
            (_, LandingKey::Aside) => None,
        }
    }

    /// Notes a key meant for the pane that `front`, if any is, replaced. Until
    /// the typing pauses, so is the next.
    fn types_past_landing(&mut self, front: Option<CardId>) {
        if !self.typing_waits(front) {
            return;
        }
        let Some(landing) = &mut self.input_focus.landing else {
            return;
        };
        let now = Instant::now();
        // Typed anew after the pause that was asked for, and lost again.
        landing.told &= now < landing.until;
        landing.until = now + TYPING_PAUSE;
        let returns = landing.card.filter(|_| landing.returns);
        if !std::mem::replace(&mut landing.told, true) {
            if let Some(card) = returns {
                let pane = self.terminal_notice_pane(card);
                self.notices
                    .record(super::terminal_notices::typing_lost_notice(card, &pane));
                return;
            }
            self.report_notice(TransientNotice::warning(
                Raised::Asked,
                "The pane you were typing in is gone. What you typed after that wasn't kept. \
                 Pause a moment, or click, to go on.",
            ));
        }
    }

    pub(super) fn update_landing(&mut self, event: LandingEvent) -> Task<Message> {
        match event {
            LandingEvent::Typed(card) => {
                self.types_past_landing(Some(card));
                Task::none()
            }
            LandingEvent::TypedAhead => {
                self.types_past_landing(self.workspace.focused());
                Task::none()
            }
            LandingEvent::HeldElsewhere(id) => {
                self.input_focus.landing.take_if(|landing| landing.id == id);
                Task::none()
            }
            LandingEvent::Pressed => {
                self.input_focus.ended_shell = None;
                self.leave_landing()
            }
            LandingEvent::Paused(id) => self.typing_paused(id),
        }
    }

    /// Hands the keyboard from the tab it waited on to the pane, unless
    /// something was typed in the meantime or the person went elsewhere.
    fn typing_paused(&mut self, id: u64) -> Task<Message> {
        let Some(landing) = self
            .input_focus
            .landing
            .as_ref()
            .filter(|landing| landing.id == id)
        else {
            return Task::none();
        };
        if self.returning(landing) {
            return typing_pause(id, TYPING_PAUSE);
        }
        let left = landing.until.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            return typing_pause(id, left);
        }
        self.leave_landing()
    }

    /// Ends the wait on a tab, and hands the keyboard to the pane if nothing
    /// else has it.
    fn leave_landing(&mut self) -> Task<Message> {
        let Some(card) = self
            .input_focus
            .landing
            .take()
            .and_then(|landing| landing.card.or(self.workspace.focused()))
        else {
            return Task::none();
        };
        // An agent's pane still to be opened is opened by what is typed now.
        if !self.card_holds_keyboard(card) || self.automation_pane_needs_open(card) {
            return Task::none();
        }
        self.type_in_page(card);
        let editor = self.restore_repository_editor_focus();
        if editor.units() > 0 {
            return editor;
        }
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        let focus = workspace_widget::focus_after_loading(
            self.card_header_widget_id(card),
            self.pane_control_for_keys(card),
        )
        .map(cosmic::Action::App);
        self.hand_over_to_pane(card, focus)
    }

    /// When the wait for the typing to pause is over, if nothing more is typed.
    #[cfg(test)]
    pub(super) fn landing_ends(&self) -> Option<Instant> {
        self.input_focus.landing.as_ref().map(|wait| wait.until)
    }

    /// When a terminal that has just ended no longer keeps its shell's chords.
    #[cfg(test)]
    pub(super) fn ended_shell_until(&self) -> Option<Instant> {
        self.input_focus.ended_shell.map(|ended| ended.until)
    }

    /// Ends the time without typing, and answers with what the window hears
    /// then.
    #[cfg(test)]
    pub(super) fn pause_typing(&mut self) -> Message {
        let landing = self.input_focus.landing.as_mut().expect("a wait");
        landing.until = Instant::now();
        let paused = Message::Landing(LandingEvent::Paused(landing.id));
        if let Some(ended) = &mut self.input_focus.ended_shell {
            ended.until = Instant::now();
        }
        paused
    }

    /// Gives the keyboard to the focused pane's own control: a chat's message
    /// input, a terminal, an editor. Every path that focuses a pane hands the
    /// keyboard over through here or through the pointer and window variants
    /// below, so what happens while the input is not drawn yet is decided in
    /// one place. Closing a dialog only gives the keyboard back to the pane
    /// that already had it, and asks [`Self::card_keyboard_focus`] directly.
    ///
    /// A chat that is still starting or changing session has no input yet.
    /// Its title holds the keyboard meanwhile and the debt is recorded;
    /// [`Self::settle_owed_keyboard`] pays it when the input appears, unless
    /// the person chose another control in between.
    pub(super) fn focus_pane_keyboard(&mut self, card: CardId) -> Task<Message> {
        // Going to a pane ends the wait for one, with the key or the press that
        // does. Any other that comes while the typing hasn't paused, as with the
        // channel shown in place of an emptied one, has it wait on.
        let unasked = self.shows_unasked();
        if unasked.is_some() || self.waits_for_a_pane() {
            // Behind a dialog too, which may be about to go with its pane.
            let paused = match unasked.and_then(|unasked| unasked.front) {
                Some(lost) if lost != card && self.workspace.focused() == Some(card) => {
                    self.land_on(Some(card), lost)
                }
                _ => Task::none(),
            };
            return Task::batch([self.focus_pane_keyboard_on_activation(), paused]);
        }
        self.input_focus.landing = None;
        let claim = self.claim_automation_pane(card);
        self.type_in_page(card);
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        self.rest_after_answer_key(card);
        let offscreen_keyboard = &mut self.shared_views.automation_interaction.offscreen_keyboard;
        let focus = if *offscreen_keyboard == Some(card) {
            *offscreen_keyboard = None;
            self.handoff_pane_keyboard(card, widget::Id::new(TOOLBAR_FOCUS_ID))
        } else {
            let entered = if self.pane_opens_on_its_controls(card) {
                // A list is there to be searched, whatever is drawn before that.
                let search = match self.cards.get(&card) {
                    Some(CardRuntime::PullRequests(pane)) => pane.review.list_search(),
                    _ => None,
                };
                workspace_widget::focus_first_within(
                    self.card_container_id(card),
                    search,
                    self.card_keyboard_focus(card),
                )
            } else {
                iced::widget::operation::focus(self.pane_control_for_keys(card))
            };
            entered.map(cosmic::Action::App)
        };
        let focus = self.hand_over_to_pane(card, focus);
        Task::batch([claim, focus])
    }

    /// The control of `card` that takes the keyboard when the pane is given it
    /// other than by the pointer.
    pub(super) fn pane_control_for_keys(&self, card: CardId) -> widget::Id {
        self.candidates_row_for_keys(card)
            .unwrap_or_else(|| self.card_keyboard_focus(card))
    }

    /// The keyboard once a pane that had it has closed. Before the pane went,
    /// `handed_to` took the keyboard: the next pane, or the toolbar while that
    /// pane was out of view. A control the person chose since then keeps it.
    pub(super) fn focus_pane_keyboard_after_close(
        &mut self,
        handed_to: crate::workspace::FocusTarget,
    ) -> Task<Message> {
        let toolbar = widget::Id::new(TOOLBAR_FOCUS_ID);
        let Some(card) = self.workspace.focused() else {
            return workspace_widget::focus_after_loading(toolbar.clone(), toolbar)
                .map(cosmic::Action::App);
        };
        self.input_focus.landing = None;
        let claim = self.claim_automation_pane(card);
        self.type_in_page(card);
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        self.rest_after_answer_key(card);
        let placeholder = match handed_to {
            crate::workspace::FocusTarget::Card(next) => self.card_header_widget_id(next),
            crate::workspace::FocusTarget::WorkspaceToolbar
            | crate::workspace::FocusTarget::Unchanged => toolbar,
        };
        let focus =
            workspace_widget::focus_after_loading(placeholder, self.pane_control_for_keys(card))
                .map(cosmic::Action::App);
        Task::batch([claim, focus])
    }

    /// Whether a key that leads to `card` goes on to the first control in it.
    /// It is a page of controls, with nothing to type into that is its own, so
    /// its tab would have the keyboard, from where Tab leads to the other tabs
    /// first. After the pointer the tab does have it, which rings nothing.
    ///
    /// The candidates' list takes it from the tab once it is read: see
    /// [`Self::hand_keyboard_to_candidates`].
    fn pane_opens_on_its_controls(&self, card: CardId) -> bool {
        !crate::interaction::pointer_pressed_last()
            && self.candidates_row_for_keys(card).is_none()
            && match self.cards.get(&card) {
                // One of the candidates waits for its comment box.
                // A branch of theirs is stepped from and scrolled.
                Some(CardRuntime::PullRequests(pane)) => {
                    pane.from_candidates.is_none() && pane.branch.is_none()
                }
                Some(CardRuntime::Automations) => !self.automation_pane_needs_open(card),
                Some(CardRuntime::Accounts) => true,
                _ => false,
            }
            && self.card_keyboard_focus(card) == self.card_header_widget_id(card)
    }

    /// Browser pane `card`'s page takes the typing, not a control over it.
    pub(super) fn type_in_page(&mut self, card: CardId) {
        #[cfg(target_os = "linux")]
        if let Some(CardRuntime::Browser(browser)) = self.cards.get_mut(&card) {
            browser.typing = None;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = card;
    }

    pub(super) fn focus_pane_keyboard_unless_held_outside(
        &mut self,
        card: CardId,
    ) -> Task<Message> {
        self.type_in_page(card);
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        let focus = self.focus_unless_held_outside(
            self.card_keyboard_focus(card),
            Some(Message::HoverKeyboardHeldOutside(card)),
            None,
        );
        self.hand_over_to_pane(card, focus)
    }

    /// Focuses `target` unless a control outside the panes and their tabs
    /// has the keyboard.
    pub(super) fn focus_unless_held_outside(
        &self,
        target: widget::Id,
        held_outside: Option<Message>,
        before_focus: Option<Message>,
    ) -> Task<Message> {
        workspace_widget::focus_unless_held_outside(
            [self.workspace_scroll_id.clone(), chrome_ui::tab_strip_id()],
            target,
            held_outside,
            before_focus,
        )
        .map(cosmic::Action::App)
    }

    /// The keyboard after a press inside the focused pane `card`. A press on
    /// a control that takes focus - a find field, transcript text being
    /// selected, a terminal - keeps it; a press anywhere else in a chat,
    /// terminal or editor puts the keyboard in that pane's own control,
    /// with the draft and caret as they were. So does one in a browser whose
    /// page waits on a dialog, which only its own controls answer, or that
    /// shows a PDF, whose own buttons take no focus.
    pub(super) fn focus_pane_keyboard_after_press(&mut self, card: CardId) -> Task<Message> {
        self.end_sign_in_return();
        self.input_focus.landing = None;
        let has_control = match self.cards.get(&card) {
            Some(CardRuntime::Chat(_) | CardRuntime::Terminal(_) | CardRuntime::Repository(_)) => {
                true
            }
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser)) => {
                browser.dialog.is_some() || self.browser_pdf(card).is_some()
            }
            _ => false,
        };
        if !has_control || !self.card_holds_keyboard(card) {
            return Task::none();
        }
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        self.rest_after_answer_key(card);
        let focus = workspace_widget::focus_card_if_outside(
            self.card_container_id(card),
            self.card_keyboard_focus(card),
        )
        .map(cosmic::Action::App);
        self.hand_over_to_pane(card, focus)
    }

    /// The keyboard after the pointer moved into `card` and focused it. It
    /// comes from another pane or from nowhere; a field outside the strip,
    /// such as sidebar search, keeps what is being typed into it.
    pub(super) fn focus_pane_keyboard_after_entry(&mut self, card: CardId) -> Task<Message> {
        // The pointer over the pane doesn't say that the typing is for it.
        if !self.card_holds_keyboard(card) || self.landed_on(card) {
            return Task::none();
        }
        if !self.automation_pane_needs_open(card) {
            return self.focus_pane_keyboard_unless_held_outside(card);
        }
        let focus = self.focus_unless_held_outside(
            self.card_keyboard_focus(card),
            Some(Message::HoverKeyboardHeldOutside(card)),
            Some(Message::AutomationPaneHoverReady(card)),
        );
        self.hand_over_to_pane(card, focus)
    }

    /// The keyboard after a step between panes that led back to `previous`,
    /// the pane it left: a control in the pane keeps what is being typed into
    /// it, and the pane takes the keyboard from anything outside it.
    pub(super) fn stayed_on_pane(&mut self, previous: Option<CardId>) -> Task<Message> {
        let Some(card) = previous.filter(|card| self.workspace.focused() == Some(*card)) else {
            return Task::none();
        };
        self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
        workspace_widget::focus_card_if_outside(
            workspace_widget::card_widget_id(card),
            self.card_keyboard_focus(card),
        )
        .map(cosmic::Action::App)
    }

    /// The keyboard after the window is activated: the focused pane's own
    /// control, unless some control kept focus while the window was away. So
    /// it is after a change nobody asked for; see [`Self::unasked`].
    pub(super) fn focus_pane_keyboard_on_activation(&mut self) -> Task<Message> {
        let Some(card) = self.workspace.focused() else {
            return Task::none();
        };
        let landed = self
            .input_focus
            .landing
            .as_ref()
            .filter(|_| self.landed_on(card))
            .map(|landing| landing.id);
        // Its tab having the keyboard doesn't open an agent's pane.
        if !self.card_holds_keyboard(card)
            || (landed.is_none() && self.automation_pane_needs_open(card))
        {
            return Task::none();
        }
        self.input_focus.keyboard_owed =
            (landed.is_none() && self.owes_chat_input(card)).then_some(card);
        let focus = match landed {
            Some(landing) => workspace_widget::focus_if_unheld_or(
                self.card_header_widget_id(card),
                Some(Message::Landing(LandingEvent::HeldElsewhere(landing))),
            ),
            None => workspace_widget::focus_if_unheld(self.card_keyboard_focus(card)),
        }
        .map(cosmic::Action::App);
        self.hand_over_to_pane(card, focus)
    }

    /// Keeps the keyboard in reach once an Enter or Space that a control took
    /// has been answered, where the answer took the control away: a menu's
    /// item, or a step of a menu or dialog that another replaces. It goes to
    /// the dialog open now, or else to the menu the key was pressed in, and once that
    /// has closed back to where it was opened from. See
    /// [`crate::ui_controls::keep_keyboard`].
    ///
    /// The press reaches the window after its control's own message, so
    /// whatever that opened or closed is settled by now. A handler that moves
    /// the keyboard itself, or an answer that comes later, needs to do so
    /// still.
    pub(super) fn keep_keyboard(&mut self) -> Task<Message> {
        if let Some(layer) = self.top_modal() {
            if self.input_focus.dialog_opener.is_none() {
                self.input_focus.dialog_opener = crate::interaction::key_popover();
            }
            return self
                .modal_focus_target(layer)
                .map_or_else(Task::none, |target| {
                    workspace_widget::focus_if_unheld(target).map(cosmic::Action::App)
                });
        }
        self.input_focus.dialog_opener = None;
        let Some(opener) = crate::interaction::key_popover() else {
            return Task::none();
        };
        let fallback = match self.workspace.focused() {
            Some(card) if self.card_holds_keyboard(card) => {
                self.input_focus.keyboard_owed = self.owes_chat_input(card).then_some(card);
                // One that was ignored closed nothing, and tapped on and on
                // would never count.
                if !crate::interaction::answer_key_spent() {
                    self.rest_pane_keys(card);
                }
                self.card_keyboard_focus(card)
            }
            Some(card) => self.card_header_widget_id(card),
            None => widget::Id::new(TOOLBAR_FOCUS_ID),
        };
        crate::ui_controls::keep_keyboard(opener, fallback).map(cosmic::Action::App)
    }

    /// Gives the keyboard to `field`, of the palette or a rename as it opens,
    /// noting where [`Self::leave_window_overlay`] returns it to.
    pub(super) fn enter_window_overlay(&mut self, field: widget::Id) -> Task<Message> {
        self.input_focus.overlay_pane = self.workspace.focused();
        self.input_focus.overlay_landing = self.input_focus.left_landing.take();
        crate::ui_controls::focus_from(field)
    }

    /// Notes that the palette opened with the keyboard left where it is, so
    /// that [`Self::leave_window_overlay`] returns it to the focused pane
    /// rather than to a control an earlier overlay left.
    pub(super) fn enter_window_overlay_unfocused(&mut self) {
        self.input_focus.overlay_pane = self.workspace.focused();
        let _ = crate::ui_controls::take_left();
    }

    /// Gives the keyboard back once the palette or a rename has closed: to the
    /// control it was on, or else to the focused pane, or to the toolbar with
    /// no pane open. A tab it only waited on gives it to the pane. A command
    /// that went to another pane takes it there, and a click that closed the
    /// palette leaves it with the pane, where a reader on the pointer types.
    pub(super) fn leave_window_overlay(&mut self) -> Task<Message> {
        let pane = self.workspace.focused();
        let waited = self
            .input_focus
            .overlay_landing
            .take()
            .map(|card| self.card_header_widget_id(card));
        let left = crate::ui_controls::take_left().filter(|control| {
            pane == self.input_focus.overlay_pane
                && !crate::interaction::pointer_pressed_last()
                && waited.as_ref() != Some(control)
        });
        if self.modal_is_open() {
            // The dialog the palette's command opened has the keyboard now.
            self.input_focus.dialog_opener = left;
        } else if let Some(control) = left {
            let fallback = pane.map_or_else(
                || widget::Id::new(TOOLBAR_FOCUS_ID),
                |card| self.card_keyboard_focus(card),
            );
            // A page of controls was left at its tab, not at the first of them.
            if control != fallback || pane.is_some_and(|card| self.pane_opens_on_its_controls(card))
            {
                if let Some(card) = pane {
                    self.rest_pane_keys(card);
                }
                return workspace_widget::focus_or(control, fallback).map(cosmic::Action::App);
            }
        }
        match pane {
            Some(card) => {
                self.rest_pane_keys(card);
                self.focus_pane_keyboard(card)
            }
            None => crate::interaction::leave_keyboard_on(widget::Id::new(TOOLBAR_FOCUS_ID))
                .map(cosmic::Action::App),
        }
    }

    /// Gives the keyboard back once the last dialog has closed: to the control
    /// that had it, which kept it beneath the dialog, or else to the one the
    /// dialog was opened from, or else to `fallback`. A reader on the pointer
    /// has it at `fallback`, where they type.
    pub(super) fn return_from_dialogs(&mut self, fallback: widget::Id) -> Task<Message> {
        let opener = self.input_focus.dialog_opener.take();
        if crate::interaction::pointer_pressed_last() {
            return iced::widget::operation::focus(fallback).map(cosmic::Action::App);
        }
        match opener {
            Some(opener) => crate::ui_controls::keep_keyboard(opener, fallback),
            None => workspace_widget::focus_if_unheld(fallback),
        }
        .map(cosmic::Action::App)
    }

    /// Has pane `card` ignore a second press of the key that closed a menu or
    /// dialog over it: the keyboard may be there by now, and an Enter meant for
    /// the menu must not send a draft, give a permission or answer the program
    /// in a terminal. Where it closed by itself, that goes for Enter and Escape
    /// both. After the pointer the next key is one of its own.
    pub(super) fn rest_pane_keys(&self, card: CardId) {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.rest_returned_keys(),
            Some(CardRuntime::Terminal(_)) => {
                crate::interaction::rest_answer_key(chat_ui::SECOND_PRESS);
            }
            _ => {}
        }
    }

    /// [`Self::rest_pane_keys`] where the keyboard may as well have come by a
    /// step between panes or a shortcut, whose next key is one of its own.
    pub(super) fn rest_after_answer_key(&self, card: CardId) {
        if crate::interaction::answer_key_pressed_last().is_some() {
            self.rest_pane_keys(card);
        }
    }

    /// Pays a debt [`Self::focus_pane_keyboard`] recorded once the chat's
    /// input is drawn. The pane's title held the keyboard in its place, so a
    /// control the person chose meanwhile keeps it. A debt for a pane that is
    /// no longer focused lapses.
    pub(super) fn settle_owed_keyboard(&mut self) -> Task<Message> {
        let Some(card) = self.input_focus.keyboard_owed else {
            return Task::none();
        };
        if self.workspace.focused() != Some(card) || !self.is_chat_card(card) {
            self.input_focus.keyboard_owed = None;
            return Task::none();
        }
        // One the typing may not be for is paid once that has paused.
        if !self.chat_input_drawn(card) || !self.card_holds_keyboard(card) || self.landed_on(card) {
            return Task::none();
        }
        self.input_focus.keyboard_owed = None;
        self.rest_after_answer_key(card);
        workspace_widget::focus_after_loading(
            self.card_header_widget_id(card),
            self.card_keyboard_focus(card),
        )
        .map(cosmic::Action::App)
    }

    /// Scrolls the control with the keyboard into view, whichever list or pane
    /// holds it, for a key that led to it.
    pub(super) fn show_keyboard(&self) -> Task<Message> {
        Task::batch([
            crate::interaction::reveal_focused(),
            self.find_keyboard_pane(),
        ])
    }

    /// Asks which pane Tab moved the keyboard into, for
    /// [`Self::follow_keyboard`] to answer. Only a pane near the view is
    /// drawn, so only one there can hold it.
    pub(super) fn find_keyboard_pane(&self) -> Task<Message> {
        let generation = self.workspace_view_generation;
        let panes = self
            .workspace
            .mounted_visibility()
            .map(|(card, _)| (card, self.card_container_id(card)))
            .collect();
        workspace_widget::keyboard_pane(panes)
            .map(move |event| cosmic::Action::App(Message::Viewport { generation, event }))
    }

    /// The view follows the keyboard: the pane Tab moved it into takes the
    /// focus, as a press in it does, and the strip brings all of it into
    /// view. See [`crate::workspace::Workspace::follow_keyboard`].
    ///
    /// `None` when that changes nothing, as for most Tabs within a pane.
    pub(super) fn follow_keyboard(
        &mut self,
        card: CardId,
        control: std::ops::Range<f32>,
    ) -> Option<Task<Message>> {
        let arrives = self.workspace.focused() != Some(card);
        let target = self.workspace.camera().target();
        // A pane that is closing takes no focus, and shows nothing new.
        let update = self.workspace.follow_keyboard(card, control).ok()?;
        if !arrives {
            return (self.workspace.camera().target() != target).then(Task::none);
        }
        let claim = self.claim_automation_pane(card);
        let view = self.apply_viewport(update, false, DurableChange::None);
        Some(Task::batch([claim, view, self.note_chosen(card)]))
    }

    /// Typing in the pane the pointer focused chooses it: from then on it is
    /// where a new pane opens, and its update is read. A modifier alone
    /// chooses nothing, and a shortcut only as [`opens_beside_focused`]
    /// says, once it runs. Returns whether this key chose the pane.
    pub(super) fn note_typing(&mut self, event: &keyboard::Event) -> bool {
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return false;
        };
        if self.input_focus.hover_focus.is_none()
            || self.workspace_inputs_blocked()
            || matches!(
                key,
                keyboard::Key::Named(
                    keyboard::key::Named::Shift
                        | keyboard::key::Named::Control
                        | keyboard::key::Named::Alt
                        | keyboard::key::Named::Super
                        | keyboard::key::Named::Meta
                        | keyboard::key::Named::Hyper
                        | keyboard::key::Named::AltGraph
                )
            )
            || self.offered_global_shortcut(event).is_some()
        {
            return false;
        }
        let chosen = self.input_focus.hover_focus.is_some_and(|hover| {
            !hover.keyboard_outside && self.workspace.focused() == Some(hover.card)
        });
        if chosen {
            self.input_focus.hover_focus = None;
        }
        chosen
    }

    /// Records whether a pane event's focus was chosen. The pointer entering
    /// a pane focuses it without choosing it, keeping the pane chosen before;
    /// a press in a pane chooses it.
    pub(super) fn note_viewport_focus(
        &mut self,
        event: WorkspaceViewportEvent,
        previous: Option<CardId>,
    ) {
        match event {
            WorkspaceViewportEvent::PointerEntered(card)
                if self.workspace.focused() == Some(card) && previous != Some(card) =>
            {
                let (explicit, remembered) = match self.input_focus.hover_focus {
                    Some(hover) if Some(hover.card) == previous => (
                        hover.explicit,
                        if hover.rested {
                            previous
                        } else {
                            hover.remembered
                        },
                    ),
                    _ => (previous, previous),
                };
                // Coming back to the pane last chosen leaves it chosen.
                self.input_focus.hover_focus = (explicit != Some(card)).then_some(HoverFocus {
                    card,
                    explicit,
                    keyboard_outside: false,
                    rested: false,
                    remembered,
                });
            }
            WorkspaceViewportEvent::PointerFocused { .. } => self.input_focus.hover_focus = None,
            // Parking the pointer on a pane while typing elsewhere, such
            // as in sidebar search, is not stopping there to read it.
            WorkspaceViewportEvent::PointerRested(card) => {
                let focused = self.workspace.focused();
                if let Some(hover) = &mut self.input_focus.hover_focus
                    && hover.card == card
                    && focused == Some(card)
                    && !hover.keyboard_outside
                {
                    hover.rested = true;
                }
            }
            _ => {}
        }
    }

    /// Whether `card` holds the focus only because the pointer passed over
    /// it. Such a pane is neither where a new pane opens nor read.
    pub(super) fn hover_focused(&self, card: CardId) -> bool {
        self.input_focus
            .hover_focus
            .is_some_and(|hover| hover.card == card)
    }

    /// The pane whose rest would change what is remembered: the one holding
    /// focus only because the pointer entered it, while the keyboard is in
    /// it and it has not been rested on yet.
    pub(super) fn rest_wanted(&self) -> Option<CardId> {
        self.input_focus
            .hover_focus
            .filter(|hover| {
                !hover.rested
                    && !hover.keyboard_outside
                    && self.workspace.focused() == Some(hover.card)
            })
            .map(|hover| hover.card)
    }

    /// The pane a new pane opens after when nothing more specific opened it:
    /// the pane last clicked, typed in, focused by a command or in front when
    /// a shortcut that opens panes was pressed, never one the pointer only
    /// passed over.
    pub(super) fn placement_anchor(&self) -> Option<CardId> {
        let focused = self.workspace.focused();
        match self.input_focus.hover_focus {
            Some(hover) if Some(hover.card) == focused => hover.explicit,
            _ => focused,
        }
    }

    /// The pane to come back to in the strip shown now: the one last
    /// clicked, typed in, focused by a command or rested on. A pane the
    /// pointer only crossed, such as on its way to the sidebar, is not where
    /// the person was. The focused pane stands in for a chosen one that is
    /// closing or has been scrolled out of sight, provided the window still
    /// holds it open. The strip can retain focus on a pane already closed
    /// in the durable state.
    pub(super) fn remembered_focus(&self) -> Option<CardId> {
        let focused = self.workspace.focused();
        let is_open = |&card: &CardId| {
            self.card_state(card)
                .is_some_and(|state| state.existence.is_open())
        };
        self.input_focus
            .hover_focus
            .filter(|hover| Some(hover.card) == focused && !hover.rested)
            .and_then(|hover| hover.remembered)
            .filter(|&card| {
                self.workspace.visibility(card) == Some(VisibilityClass::Visible)
                    && !self.closes_out_of_sight(card)
            })
            .filter(is_open)
            .or_else(|| focused.filter(is_open))
    }

    /// Answers a key, with the projection its answer needs. A key that
    /// does something projects everything, as the rest of `update` does:
    /// what it did may move the focus, close a surface or change what any
    /// part of the workspace shows, and nothing after it is relied on to
    /// project that. Only an answer that changed nothing a projection
    /// reads projects nothing: a key nothing took, a key a dialog's or the
    /// palette's own field answers, a step with nowhere to go. Typing
    /// reaches those at input rate.
    pub(super) fn key_event(
        &mut self,
        event: keyboard::Event,
        captured: bool,
    ) -> (Task<Message>, Projection) {
        self.input_focus.held_key.note(&event);
        self.merge_pull_request.note_key(&event);
        // The palette's search field marks the Enter it answers just before
        // that press arrives here; whatever answers the press spends the
        // mark, so no later Enter, such as a focused row's, inherits it.
        let palette_field_entered = matches!(
            event,
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                ..
            }
        ) && self.palette.take_query_entered();
        // A surface answered this Escape before the window saw it: running
        // the chain too would answer it twice, such as by closing the menu
        // whose question an account popover withdrew, or the Files dialog
        // the image viewer just closed back to. A select's menu answers it
        // within its control, which sends nothing.
        let answered = std::mem::take(&mut self.input_focus.escape_answered);
        if is_escape_press(&event) && (crate::interaction::take_menu_escape() | answered) {
            return (Task::none(), Projection::Unchanged);
        }
        if self.quick_chat_answered(&event) {
            return (Task::none(), Projection::Unchanged);
        }
        // An open page menu has every key until it closes.
        #[cfg(target_os = "linux")]
        if let Some(task) = self.browser_menu_key(&event) {
            return (task, Projection::Unchanged);
        }
        // Text typed into the palette or a rename before its surface has the
        // keyboard goes into its field.
        #[cfg(target_os = "linux")]
        if let Some(task) = self.window_overlay_type_ahead(&event) {
            return (task, Projection::Full);
        }
        if let keyboard::Event::ModifiersChanged(modifiers) = &event {
            self.keyboard_modifiers = *modifiers;
        }
        if let Some(answer) = self.dialog_key_event(&event, captured) {
            return answer;
        }
        if let Some(answer) = self.landing_key_event(&event, captured) {
            return answer;
        }
        if self.note_typing(&event) {
            let read = self.acknowledge_active_pane();
            let (task, _) = self.answer_key(event, captured, palette_field_entered);
            return (Task::batch([read, task]), Projection::Full);
        }
        self.answer_key(event, captured, palette_field_entered)
    }

    /// Answers a key that no dialog took first; see [`Self::key_event`].
    /// `palette_field_entered` when the widget that captured it was the
    /// palette's search field, which leaves Enter to the palette.
    pub(super) fn answer_key(
        &mut self,
        event: keyboard::Event,
        captured: bool,
        palette_field_entered: bool,
    ) -> (Task<Message>, Projection) {
        // Letting go of a dictation shortcut held down ends push-to-talk,
        // whatever has the keyboard now.
        if let keyboard::Event::KeyReleased { physical_key, .. } = &event
            && self.dictation_key_released(*physical_key)
        {
            return (Task::none(), Projection::Full);
        }
        if !captured
            && !self.workspace_inputs_blocked()
            && !self.input_focus.input_trace.keyboard(&event).in_field()
            && workspace_widget::global_shortcut(
                &event,
                &self.settings.keyboard_shortcuts,
                self.pressed_pane(&event),
            )
            .is_none()
            && let keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                repeat,
                ..
            } = &event
            && settings::primary_alone(modifiers.control(), modifiers.alt(), modifiers.logo())
            && modifiers.shift()
            && crate::interaction::latin_key(key, *physical_key) == Some('s')
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card)
        {
            // A diff's header offers the file's staging, and the chord does
            // what that button does.
            // Held down it would go on through files nobody has read, and
            // where the header offers nothing there is nothing to do.
            if runtime.shows_diff() {
                if *repeat || !self.finishes_file(card) {
                    return (Task::none(), Projection::Unchanged);
                }
                return (self.finish_review_file(card), Projection::Full);
            }
            let stage = runtime.selected_staging_selection(true).is_some();
            if stage || runtime.selected_staging_selection(false).is_some() {
                return (
                    self.dispatch(Message::Repository(RepositoryAction::StageSelected {
                        card,
                        stage,
                    })),
                    Projection::Full,
                );
            }
        }
        if crate::tab_history::released(&event) {
            self.tab_history.finish(self.workspace.focused());
        }
        if crate::tab_history::modifiers_released(&event, self.workspace_cycle_modifiers)
            && let Some(since) = self.chrome_ui.workspace_preview_since
        {
            // A window losing focus is told its modifiers are released
            // just before it is told about the focus. Deciding one
            // message later lets that cancel instead of commit.
            self.workspace_cycle_modifiers = keyboard::Modifiers::empty();
            return (
                cosmic::task::message(Message::WorkspaceSwitcherReleased(since)),
                Projection::Full,
            );
        }
        // A dialog had its say in `dialog_key_event`, and its own controls
        // have seen the key: nothing it covers acts on one, be that the
        // palette, a rename or the pane. The releases above go on, as what
        // they end began before the dialog opened.
        if self.modal_is_open() {
            self.close_account_popups();
            return (Task::none(), Projection::Unchanged);
        }
        if let Some(answer) =
            self.palette_key_event_captured(&event, captured && !palette_field_entered)
        {
            return answer;
        }
        if self.chrome_ui.workspace_preview.is_some() {
            return (self.workspace_switcher_key(&event), Projection::Full);
        }
        if !self.workspace_inputs_blocked()
            && !self.focused_repository_is_saving()
            && let Some(backwards) = crate::tab_history::step_direction(&event)
        {
            // A pane hidden while it closes is not a place to step to.
            let available: Vec<_> = self.workspace.shown().collect();
            self.tab_history.retain(|id| {
                self.durable
                    .cards
                    .iter()
                    .any(|card| card.id == id && card.existence.is_open())
            });
            let previous = self.workspace.focused();
            if let Some(id) = self.tab_history.step(&available, previous, backwards)
                && let Ok(update) = self.workspace.step_to(id)
            {
                let task = self.apply_viewport(update, true, DurableChange::None);
                return (
                    Task::batch([task, self.stayed_on_pane(previous)]),
                    Projection::Full,
                );
            }
            // No pane to step to: only the history's cycle changed.
            return (Task::none(), Projection::Unchanged);
        }
        if let Some(answer) = self.chrome_key_event_captured(&event, captured) {
            return answer;
        }
        if is_escape_press(&event)
            && let Some(dismiss) = self.account_question_escape(captured)
        {
            return (self.dispatch(dismiss), Projection::Full);
        }
        if let Some(task) = self.account_key_event(&event) {
            return (task, Projection::Full);
        }
        // The pickers answer Escape on their own surfaces, back where they
        // opened from; this answers it while a surface is not drawn. The
        // composer's menus return to the composer.
        if is_escape_press(&event)
            && let Some(card) = self.composing_card()
            && !self.pane_content_inputs_blocked(card)
            && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && let Some(opener) = runtime.open_picker_opener()
        {
            let target = runtime.target;
            return (
                self.handle_chat_ui(chat_ui::Action::DismissPicker(target, opener)),
                Projection::Full,
            );
        }
        if is_escape_press(&event)
            && self
                .composing_card()
                .is_some_and(|card| !self.pane_content_inputs_blocked(card))
            && self.dismiss_chat_picker()
        {
            return (
                self.composing_card().map_or_else(Task::none, |card| {
                    self.rest_pane_keys(card);
                    iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                        .map(cosmic::Action::App)
                }),
                Projection::Full,
            );
        }
        // Behind the composer's own menus, and before anything beneath.
        if let Some(answer) = self.quick_chat_key(&event, captured) {
            return answer;
        }
        if let Some(answer) = self.page_box_key(&event, captured) {
            return answer;
        }
        if is_escape_press(&event) && !captured && !self.modal_is_open() {
            // A hover card or completion popup over the focused repository
            // editor closes before Find or outer overlays even when focus is
            // outside the buffer, provided no pane overlay covers it.
            if let Some(card) = self.workspace.focused()
                && !self.pane_content_inputs_blocked(card)
                && matches!(
                    self.cards.get(&card),
                    Some(CardRuntime::Repository(runtime)) if runtime.has_editor_results()
                )
            {
                return (
                    self.dispatch(Message::Repository(RepositoryAction::Language {
                        card,
                        action: repository_widget::EditorLspAction::Dismiss,
                    })),
                    Projection::Full,
                );
            }
            // Ahead of the inspector and the sidebar because the find
            // bar is the innermost thing the user is looking at, and
            // behind any open modal layer above.
            if let Some(card) = self.focused_repository_card_with_find() {
                return (
                    self.dispatch(Message::Repository(RepositoryAction::CloseFind { card })),
                    Projection::Full,
                );
            }
            // The sidebar answers an Escape pressed in it. One pressed in a
            // pane is the pane's, and leaves the search over there alone.
            if self.sidebar_state.controls_expanded()
                && !self
                    .workspace
                    .focused()
                    .is_some_and(|card| self.card_holds_keyboard(card))
            {
                return (
                    self.dispatch(Message::Sidebar(SidebarAction::ToggleControls)),
                    Projection::Full,
                );
            }
            // An inspector covering a narrow pane's content closes
            // like the other surfaces over it.
            if let Some(card) = self.workspace.focused()
                && self.pane_inspectors.is_open(card)
                && self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay)
            {
                return (self.close_pane_inspector_overlay(card), Projection::Full);
            }
            // A pointer-dwell hover card over another visible repository pane
            // also dismisses on Escape rather than staying orphaned.
            if let Some(card) = self.durable.cards.iter().find_map(|state| {
                (state.existence == Existence::Open
                    && self
                        .workspace
                        .visibility(state.id)
                        .is_some_and(VisibilityClass::is_mounted)
                    && !self.pane_content_inputs_blocked(state.id)
                    && matches!(
                        self.cards.get(&state.id),
                        Some(CardRuntime::Repository(runtime)) if runtime.has_editor_results()
                    ))
                .then_some(state.id)
            }) {
                return (
                    self.dispatch(Message::Repository(RepositoryAction::Language {
                        card,
                        action: repository_widget::EditorLspAction::Dismiss,
                    })),
                    Projection::Full,
                );
            }
            // An inline clone form on the start page closes on Escape and
            // returns the keyboard to its opener.
            if self.start_page().is_some() && self.start_ui.asks_what_to_clone() {
                return (
                    self.dispatch(Message::Start(start_ui::Action::Clone(
                        start_ui::clone::Action::Cancel,
                    ))),
                    Projection::Full,
                );
            }
            // Last, behind everything drawn in front of the pane.
            if let Some(dismiss) = self.pane_escape() {
                return (self.dispatch(dismiss), Projection::Full);
            }
            // Only from the pane itself: on a control of the toolbar or the
            // sidebar the key isn't about what the pane shows.
            if !self.input_focus.input_trace.escaped_outside_panes()
                && let Some(task) = self
                    .return_to_review_row()
                    .or_else(|| self.return_to_file_row())
                    .or_else(|| self.return_to_file_search())
            {
                return (task, Projection::Full);
            }
        }
        // A chord typed at a dialog is not the workspace's to act on:
        // the close chord must not close the card behind the dialog.
        // The dialog is an overlay, so it has already seen the
        // keystroke by the time this runs, and what it does with one
        // is its own affair.
        if self.workspace_inputs_blocked() {
            // The dialog's own fields answer what is typed at it, as their own
            // messages: this changed nothing.
            return (Task::none(), Projection::Unchanged);
        }
        if let Some(task) = self.chat_menu_key(&event, captured) {
            return (task, Projection::Full);
        }
        // Behind every popup, question and overlay in front of the pane.
        if let Some(answer) = self.pane_image_key(&event, captured) {
            return answer;
        }
        // Behind an image open over it, Find in a chat pane closes on Escape.
        if let Some(answer) = self.pane_find_key(&event, captured) {
            return answer;
        }
        // Behind an image open over it, a subagent's transcript goes back to
        // the conversation's.
        if let Some(answer) = self.pane_subagent_key(&event, captured) {
            return answer;
        }
        if let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && self
                .terminal_ui
                .find
                .get(&card)
                .is_some_and(|find| find.open)
            && let keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                ..
            } = &event
            && *key == keyboard::key::Named::Escape
            && !captured
        {
            return (
                self.handle_terminal_find(terminal_ui::Action::Close(card)),
                Projection::Full,
            );
        }
        #[cfg(target_os = "linux")]
        if !captured
            && is_escape_press(&event)
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && matches!(
                self.cards.get(&card),
                Some(CardRuntime::Browser(browser))
                    if browser.dialog.is_none() && browser.find.is_some()
            )
        {
            return (
                self.update_browser_view(card, browser_view::Action::CloseFind),
                Projection::Full,
            );
        }
        // A comparison of the open buffer has no editor to take Undo and
        // Redo, so they step the buffer from here, ahead of the workspace's
        // actions on the same chords. The Find field keeps its own.
        if !captured
            && let keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            } = &event
            && let Some(command) = history_chord(key, *physical_key, *modifiers)
            && !self.input_focus.input_trace.keyboard(&event).in_field()
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && let Some(CardRuntime::Repository(runtime)) = self.cards.get(&card)
            && !runtime.find_input_is_focused()
            && runtime.steps_history_in_diff(command == HistoryCommand::Redo)
        {
            let step = match command {
                HistoryCommand::Undo => RepositoryAction::Undo { card },
                HistoryCommand::Redo => RepositoryAction::Redo { card },
            };
            return (self.dispatch(Message::Repository(step)), Projection::Full);
        }
        // The focused Find field also captures F3. Consult the binding so
        // the workspace keeps both the initial press and repeats of its chord.
        if let Some(card) = self.focused_repository_card_with_find()
            && let Some(action) = editor_assistance::find_next_key_action(card, &event)
            && !workspace_widget::is_global_shortcut_press(
                &event,
                &self.settings.keyboard_shortcuts,
                self.pressed_pane(&event),
            )
        {
            return (self.dispatch(Message::Repository(action)), Projection::Full);
        }
        #[cfg(target_os = "linux")]
        if !captured
            && !self.input_focus.input_trace.keyboard(&event).in_field()
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Browser(_)))
            && let Some(message) = browser_shortcut(card, &event)
        {
            return (self.dispatch(message), Projection::Full);
        }
        // A pane's one-line fields, such as Find's, capture every key they are
        // given, those they do nothing with too.
        let in_field_of_pane = || {
            chat_ui::own_message_key(&event).is_some()
                && !self.input_focus.input_trace.keyboard(&event).in_field()
                && !workspace_widget::is_global_shortcut_press(
                    &event,
                    &self.settings.keyboard_shortcuts,
                    self.pressed_pane(&event),
                )
        };
        if (!captured || in_field_of_pane())
            && let Some(task) = self.chat_scroll_key(&event)
        {
            return (task, Projection::Full);
        }
        // The arrows walk the candidates, Space selects one and Enter opens
        // it; a page goes back with Escape and writes feedback with c.
        if !captured
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Work))
            && self.page_box_written().is_none()
            && let Some(action) = self.candidates_ui.key(&event)
        {
            return (self.update_candidates_ui(action), Projection::Full);
        }
        if !captured && let Some(task) = self.candidate_key(&event) {
            return (task, Projection::Full);
        }
        if is_save_press(&event)
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Repository(_)))
        {
            return (
                self.dispatch(Message::Repository(RepositoryAction::Save {
                    card,
                    overwrite: false,
                })),
                Projection::Full,
            );
        }
        // The file editor handles font zoom through its own key binding and
        // captures it; diffs, previews, and other non-editor surfaces of a
        // repository or pull-request review pane handle the same chord here,
        // leaving editable inputs (Find, comment boxes, commit boxes) alone.
        if !captured
            && let keyboard::Event::KeyPressed {
                key,
                physical_key,
                modifiers,
                ..
            } = &event
            && let Some(delta) = crate::interaction::font_zoom_chord(key, *physical_key, *modifiers)
            && !self.input_focus.input_trace.keyboard(&event).in_field()
            && !self.input_focus.input_trace.in_text_field(&event)
            && let Some(card) = self.workspace.focused()
            && !self.pane_content_inputs_blocked(card)
            && match self.cards.get(&card) {
                Some(CardRuntime::Repository(runtime)) => {
                    runtime.find_available() && !runtime.find_input_is_focused()
                }
                Some(CardRuntime::PullRequests(pane)) => {
                    pane.review.selected().is_some()
                        && pane.runtime.find_available()
                        && !pane.runtime.find_input_is_focused()
                }
                _ => false,
            }
        {
            return (
                self.dispatch(Message::ZoomFont {
                    card,
                    delta,
                    editor: true,
                }),
                Projection::Full,
            );
        }
        let focused = self.pressed_pane(&event);
        let keyboard = self.input_focus.input_trace.keyboard(&event);
        let shortcut = self.offered_global_shortcut(&event).filter(|_| {
            !workspace_widget::deferred_shortcut_taken(&event, captured, focused, keyboard)
        });
        // Pressed over a pane the pointer focused, it is aimed at that pane:
        // unlike a click on the sidebar or a menu, no pointer had to cross
        // the pane to get here.
        let chosen = shortcut
            .filter(|command| opens_beside_focused(*command))
            .and(self.workspace.focused())
            .filter(|card| self.hover_focused(*card))
            .map(|card| self.note_chosen(card));
        let (task, projection) = match shortcut {
            // Find looks in what has the keyboard, not the pane behind it.
            Some(workspace_widget::GlobalShortcut::FindInPane)
                if keyboard.in_field() && !self.workspace_inputs_blocked() =>
            {
                (self.dispatch(Message::FocusProjectSearch), Projection::Full)
            }
            Some(workspace_widget::GlobalShortcut::Dictate) => {
                let held = match event {
                    keyboard::Event::KeyPressed { physical_key, .. } => Some(physical_key),
                    _ => None,
                };
                (self.dictate_focused(held), Projection::Full)
            }
            Some(
                command @ (workspace_widget::GlobalShortcut::CommandPalette
                | workspace_widget::GlobalShortcut::RunSavedCommand),
            ) => {
                let modifiers = match event {
                    keyboard::Event::KeyPressed { modifiers, .. } => modifiers,
                    _ => keyboard::Modifiers::empty(),
                };
                let projection = self.palette_projection();
                (self.run_workspace_command(command, modifiers), projection)
            }
            Some(workspace_widget::GlobalShortcut::QuickChat) => {
                (self.open_quick_chat(), self.palette_projection())
            }
            // Held down it would go on through files nobody has read.
            Some(
                command @ (workspace_widget::GlobalShortcut::ReviewNextChange
                | workspace_widget::GlobalShortcut::ReviewPreviousChange),
            ) if matches!(event, keyboard::Event::KeyPressed { repeat: true, .. })
                && self.workspace.focused().is_some_and(|card| {
                    let forward = command == workspace_widget::GlobalShortcut::ReviewNextChange;
                    self.goes_past_changes(card, forward)
                }) =>
            {
                (Task::none(), Projection::Unchanged)
            }
            Some(workspace_widget::GlobalShortcut::ToggleInspector) => {
                (self.toggle_inspector_by_key(keyboard), Projection::Full)
            }
            Some(command) => {
                let modifiers = match event {
                    keyboard::Event::KeyPressed { modifiers, .. } => modifiers,
                    _ => keyboard::Modifiers::empty(),
                };
                (
                    self.run_workspace_command(command, modifiers),
                    Projection::Full,
                )
            }
            None => match (!captured)
                .then(|| {
                    self.type_into_chat_input(&event)
                        .or_else(|| self.type_into_answer(&event))
                })
                .flatten()
            {
                Some(typed) => (typed, Projection::Full),
                // Nothing answered the key: a key a text field took,
                // a release or a modifier change. What it changed on
                // the way here, the held modifiers, the tab history's
                // cycle and a copy's intent, is read by no projection.
                // Typing comes this way at input rate.
                None => (Task::none(), Projection::Unchanged),
            },
        };
        match chosen {
            Some(read) => (Task::batch([read, task]), Projection::Full),
            None => (task, projection),
        }
    }

    /// Text typed while a chat pane is focused but nothing took the key -
    /// its transcript, a button or nothing at all holding the keyboard -
    /// goes into its message input at the caret, which then keeps the
    /// keyboard. Chords stay with whatever they belong to, such as copying a
    /// transcript selection. `None` when the key typed nothing, and so
    /// changed nothing.
    pub(super) fn type_into_chat_input(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        let text = typed(event)?;
        let card = self.composing_card()?;
        if !self.chat_input_drawn(card) || !self.card_holds_keyboard(card) {
            return None;
        }
        // An open picker's search field stands in for the input, and is
        // where the keyboard already belongs.
        let target = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.focus_control() == "chat-composer" => {
                runtime.target
            }
            _ => return None,
        };
        let mut tasks: Vec<Task<Message>> = text
            .chars()
            .map(|character| {
                self.handle_chat_ui(chat_ui::Action::Composer(
                    target,
                    iced::widget::text_editor::Action::Edit(
                        iced::widget::text_editor::Edit::Insert(character),
                    ),
                ))
            })
            .collect();
        self.input_focus.keyboard_owed = None;
        tasks.push(
            iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                .map(cosmic::Action::App),
        );
        Some(Task::batch(tasks))
    }

    /// The same for a pull request pane on a description: what is typed there
    /// goes into the box beneath, which answers it. A space alone begins
    /// nothing.
    pub(super) fn type_into_answer(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let text = typed(event)?;
        let card = self.workspace.focused()?;
        if !self.card_holds_keyboard(card) {
            return None;
        }
        let Some(CardRuntime::PullRequests(pane)) = self.cards.get(&card) else {
            return None;
        };
        if pane.branch.is_some() {
            return None;
        }
        // Going through the candidates, the box takes text from the start.
        let answer = if pane.from_candidates.is_some() {
            pane.review.triage_id()
        } else {
            pane.review.answer_id()
        };
        let answer = answer?.clone();
        // One typed right after a word, before the box has the keyboard, is
        // part of it.
        if text.trim().is_empty() && pane.review.answer_is_empty() {
            return None;
        }
        let mut tasks: Vec<Task<Message>> = text
            .chars()
            .map(|character| {
                self.apply_pull_request_review(
                    card,
                    pull_request_review::Action::Discussion(
                        pull_request_review::discussion_ui::Action::CommentBox(
                            iced::widget::text_editor::Action::Edit(
                                iced::widget::text_editor::Edit::Insert(character),
                            ),
                        ),
                    ),
                )
            })
            .collect();
        tasks.push(iced::widget::operation::focus(answer).map(cosmic::Action::App));
        Some(Task::batch(tasks))
    }

    pub(super) fn card_container_id(&self, card: CardId) -> widget::Id {
        self.card_chrome.get(&card).map_or_else(
            || workspace_widget::card_widget_id(card),
            |chrome| chrome.container_id.clone(),
        )
    }

    /// Where keyboard focus for `card` lands: on its tab while the typing may
    /// be for another pane, so that whatever gives the keyboard back meanwhile,
    /// such as a dialog that closes, leaves it there; see [`Landing`].
    pub(super) fn card_keyboard_focus(&self, card: CardId) -> widget::Id {
        if self.landed_on(card) {
            return self.card_header_widget_id(card);
        }
        if self.pane_inspector_layout(card) == Some(InspectorLayout::Overlay) {
            return card_control_id(card, "inspector.toggle");
        }
        // The box a page hosts, while the person writes in it.
        if let Some(written) = self.page_box_written()
            && self.hosting_pane(written) == card
        {
            return card_control_id(written, "chat-composer");
        }
        match self.cards.get(&card) {
            Some(CardRuntime::Terminal(_)) => self
                .card_chrome
                .get(&card)
                .map(|chrome| chrome.focus_id.clone())
                .unwrap_or_else(|| workspace_widget::card_focus_id(card)),
            // Until its input is drawn the pane's title holds the keyboard
            // in its place: a focus aimed at a control that is not in the
            // tree blurs every widget instead. See `focus_pane_keyboard`.
            // An image viewer over the transcript holds the pane's keyboard
            // in the composer's place, so a press on the image or a return
            // to the pane leaves the arrows browsing. What is typed still
            // reaches the composer (`type_into_chat_input`).
            Some(CardRuntime::Chat(runtime))
                if self.chat_input_drawn(card)
                    && runtime.image_viewer.is_some()
                    && runtime.focus_control() == "chat-composer" =>
            {
                chat_ui::images::viewer_focus(card)
            }
            Some(CardRuntime::Chat(runtime)) if self.chat_input_drawn(card) => {
                card_control_id(card, runtime.focus_control())
            }
            // A rendered preview takes the keyboard to page through it, as
            // the buffer does to edit; either yields to an open find strip.
            Some(CardRuntime::Repository(runtime)) => match runtime
                .editor_focus_target(card)
                .or_else(|| runtime.preview_focus_target(card))
                .or_else(|| runtime.diff_focus_target(card))
            {
                Some(_) if runtime.find_is_open() => repository_widget::find_focus_id(card),
                Some(target) => target,
                None => runtime
                    .diff_focus_target(card)
                    .unwrap_or_else(|| self.card_header_widget_id(card)),
            },
            Some(CardRuntime::PullRequests(pane)) if pane.branch.is_some() => {
                self.card_header_widget_id(card)
            }
            Some(CardRuntime::PullRequests(pane))
                if pane.review.selected().is_some() && pane.runtime.find_is_shown() =>
            {
                repository_widget::find_focus_id(card)
            }
            Some(CardRuntime::PullRequests(pane)) if pane.review.selected().is_some() => pane
                .runtime
                .diff_focus_target(card)
                .unwrap_or_else(|| self.card_header_widget_id(card)),
            // One of the candidates is answered, or passed over, from the box
            // beneath its description.
            Some(CardRuntime::PullRequests(pane)) if pane.from_candidates.is_some() => pane
                .review
                .triage_id()
                .cloned()
                .unwrap_or_else(|| self.card_header_widget_id(card)),
            // A page that waits on a dialog takes no typing, and its dialog
            // the keys that answer it. A PDF shown in its place scrolls.
            #[cfg(target_os = "linux")]
            Some(CardRuntime::Browser(browser)) => match &browser.dialog {
                Some(asked) => browser_dialog::focus_id(card, asked),
                None => self.browser_pdf(card).map_or_else(
                    || self.card_header_widget_id(card),
                    |(_, pages)| pages.focus_id(),
                ),
            },
            // Arriving at settings means looking for one, so the keyboard
            // lands in its search field.
            Some(CardRuntime::Settings) if self.project_page.project().is_some() => {
                cagents_ui_settings::project_page::focus()
            }
            Some(CardRuntime::Settings) => crate::settings_widgets::search_id(),
            Some(CardRuntime::Accounts) => self
                .account_ui
                .link_home_input()
                .unwrap_or_else(|| self.card_header_widget_id(card)),
            // An ended card without its final screen answers the keyboard
            // with its primary action, which Enter then presses.
            Some(CardRuntime::Completed) if self.ended_terminal(card).is_some() => {
                card_control_id(card, "ended.relaunch")
            }
            _ => self.card_header_widget_id(card),
        }
    }
}

/// What a key press types, unless it is part of a chord.
fn typed(event: &keyboard::Event) -> Option<&str> {
    let keyboard::Event::KeyPressed {
        text: Some(text),
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    (!crate::interaction::is_chord(*modifiers)
        && !text.is_empty()
        && !text.chars().any(char::is_control))
    .then_some(text.as_str())
}

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn state_tracks_escape_consumption_and_card_cleanup() {
        let mut state = State::default();
        let hovered = CardId::new();
        let explicit = CardId::new();
        state.keyboard_owed = Some(hovered);
        state.escape_answered = true;
        state.hover_focus = Some(HoverFocus {
            card: hovered,
            explicit: Some(explicit),
            keyboard_outside: false,
            rested: false,
            remembered: None,
        });

        assert!(state.take_escape_answered());
        assert!(!state.take_escape_answered());

        state.clear_card_references(explicit);
        assert_eq!(state.keyboard_owed, Some(hovered));
        assert_eq!(
            state.hover_focus.as_ref().and_then(|hover| hover.explicit),
            None
        );

        state.clear_card_references(hovered);
        assert_eq!(state.keyboard_owed, None);
        assert!(state.hover_focus.is_none());
    }
}
