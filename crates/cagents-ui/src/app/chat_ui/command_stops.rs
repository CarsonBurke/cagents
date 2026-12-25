//! Stopping a command the agent left running, without a word to the agent.
//!
//! The provider ends the command, and only its list of what still runs says
//! that it has. Until then Stop reads as stopping, for as long as an answer
//! can be expected.

use super::*;
use crate::agent::background::Task as LeftRunning;
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

/// Longer than a provider takes to end a command that has to be made to.
const PATIENCE: Duration = Duration::from_secs(30);
const REASSURANCE: &str = "The chat stays open";
/// Stop on the closing line, whichever command it is for: the keyboard stays
/// on it from one to the next.
pub(super) const STOP_CONTROL: &str = "stop-left-running";
const MENU: &str = "stop-left-running.commands";
/// How much of a command a note names it by.
const NAMED_CHARS: usize = 40;

/// What this window asked to have stopped, each by the row of the command.
#[derive(Debug, Default)]
pub(super) struct CommandStops {
    asked: Vec<Asked>,
    /// The command last said not to have been stopped.
    refused: Option<String>,
    /// Whether the menu of commands to stop is open.
    pub(super) menu: bool,
    /// Whether Stop, or its open menu, has the keyboard.
    pub(super) keyboard: bool,
    pub(super) line: Rc<MenuLine>,
}

/// Whether the closing line is in view with its menu open. A row out of view
/// hears of no frame, so the transcript's column is what tells that it went.
#[derive(Debug, Default)]
pub(super) struct MenuLine {
    /// Seen since the column last asked.
    seen: Cell<bool>,
    was_seen: Cell<bool>,
}

impl MenuLine {
    /// Tells once, after a frame in which the line was no longer seen. A menu
    /// closed otherwise is told of too, with nothing left to do.
    pub(super) fn report_gone(
        &self,
        target: Target,
        shell: &mut iced::advanced::Shell<'_, Message>,
    ) {
        let seen = self.seen.take();
        if self.was_seen.replace(seen) && !seen {
            shell.publish(action(Action::CommandStopsOutOfSight(target)));
        }
    }
}

#[derive(Debug)]
struct Asked {
    item: String,
    at: Instant,
    /// The failure the conversation told of before, which isn't this one's.
    failed_before: Option<chat::Unstopped>,
}

impl CommandStops {
    fn stopping(&self, item: &str) -> bool {
        self.asked.iter().any(|asked| asked.item == item)
    }

    fn forget(&mut self, item: &str) {
        self.asked.retain(|asked| asked.item != item);
    }
}

impl Runtime {
    fn left_running(&self, item: &str) -> Option<&LeftRunning> {
        self.snapshot
            .left_running
            .listed
            .iter()
            .find(|task| task.item.as_deref() == Some(item))
    }

    /// Whether a command left running can be stopped from here. Not while the
    /// agent is at work, which may be waiting for the command.
    fn stops_commands(&self) -> bool {
        self.snapshot.capabilities.stops_background
            && !self.snapshot.left_running.is_empty()
            && self.snapshot.read_only_reason.is_none()
            && self.connected()
            && !self.closed_elsewhere
            && self.snapshot.activity() == crate::agent::ActivityState::LeftRunning
    }

    /// The commands that can be stopped from here, each with its row's id.
    fn stoppable_commands(&self) -> Vec<(&str, &LeftRunning)> {
        if !self.stops_commands() {
            return Vec::new();
        }
        self.snapshot
            .left_running
            .listed
            .iter()
            .filter(|task| task.command)
            .filter_map(|task| Some((task.item.as_deref()?, task)))
            .collect()
    }

    /// What the closing line draws of all this.
    pub(super) fn command_stops_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let stops = &self.command_stops;
        let mut hasher = crate::fingerprint::hasher();
        (stops.menu, stops.keyboard).hash(&mut hasher);
        for (item, task) in self.stoppable_commands() {
            (item, &task.label, stops.stopping(item)).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Stop for what the agent left running, on the line that names it. It
    /// ends the one command there is, and with several asks which.
    pub(super) fn closing_stop(&self) -> Option<Element<'static, Message>> {
        let commands = self.stoppable_commands();
        let (item, task) = *commands.first()?;
        let several = commands.len() > 1;
        let open = several && self.command_stops.menu;
        let stopping = commands
            .iter()
            .all(|(item, _)| self.command_stops.stopping(item));
        let named = match (several, stopping) {
            (false, _) => called(task),
            (true, false) => "a command",
            (true, true) => "the commands",
        };
        let press = if several {
            Action::CommandStopsMenu(self.target, !open)
        } else {
            self.stop_action(item)
        };
        let (label, ink): (_, fn(&cosmic::Theme) -> iced::widget::text::Style) = if stopping {
            ("Stopping…", disabled_text)
        } else {
            ("Stop", design::timeline_text)
        };
        let name = stop_name(named, stopping);
        let button = widget::button::custom(
            design::transcript(label)
                .class(cosmic::theme::Text::Custom(ink))
                .wrapping(iced::widget::text::Wrapping::None),
        )
        .name(name.clone())
        .id(card_control_id(self.target.card, STOP_CONTROL))
        .class(crate::ui_controls::control_style(open, None))
        .padding(iced::Padding::from([0.0, 4.0]))
        .focus_stop(stopping)
        .on_press_maybe((!stopping).then(|| action(press)));
        let button = crate::interaction::tooltip_above(
            button,
            crate::interaction::RichTip::new(name).note(REASSURANCE),
        );
        // The same widgets for one command as for several, so that Stop keeps
        // the keyboard as they end.
        Some(crate::ui_controls::popover(
            self.notes_stop_keyboard(button, !open),
            open.then(|| self.stop_menu(&commands)),
            widget::popover::Position::Top,
            self.picker_close(STOP_CONTROL, Action::CommandStopsMenu(self.target, false)),
        ))
    }

    /// The commands to choose from. It stays open as one is stopped, and
    /// shows that it is.
    fn stop_menu(&self, commands: &[(&str, &LeftRunning)]) -> Element<'static, Message> {
        let rows: Vec<Element<'static, Message>> = commands
            .iter()
            .map(|(item, task)| crate::interaction::keyboard_list_row(self.stop_choice(item, task)))
            .collect();
        let rows = widget::column::with_children(rows)
            .spacing(space::XXS)
            .width(design::MODEL_POPUP_WIDTH);
        let rows = crate::interaction::keyboard_list(rows, true);
        let rows = widget::container(crate::ui_controls::pointer_moves_focus(rows))
            .id(card_control_id(self.target.card, MENU));
        self.notes_stop_keyboard(rows, true)
    }

    fn stop_choice(&self, item: &str, task: &LeftRunning) -> Element<'static, Message> {
        let stopping = self.command_stops.stopping(item);
        let command = called(task).to_owned();
        let mut cells: Vec<Element<'static, Message>> = vec![
            crate::ui_controls::fade_text(command.clone())
                .width(Length::Fill)
                .into(),
        ];
        if stopping {
            cells.push(
                design::caption("Stopping…")
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
            );
        }
        let row = widget::button::custom(
            widget::row::with_children(cells)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center),
        )
        .name(stop_name(&command, stopping))
        .id(card_control_id(
            self.target.card,
            &stop_choice_control(item),
        ))
        .class(crate::sidebar::menu_row_style())
        .padding([step::GAP_XS, step::GAP_S])
        .width(Length::Fill)
        .focus_stop(stopping)
        .on_press_maybe((!stopping).then(|| action(self.stop_action(item))));
        crate::interaction::tooltip_above(row, command)
    }

    fn stop_action(&self, item: &str) -> Action {
        Action::Command(self.target, Command::StopBackground { item: item.into() })
    }

    /// `controls`, which say whether the keyboard is on one of them while
    /// `heard`: the button leaves that to its menu once it is open.
    fn notes_stop_keyboard(
        &self,
        controls: impl Into<Element<'static, Message>>,
        heard: bool,
    ) -> Element<'static, Message> {
        let target = self.target;
        let known = self.command_stops.keyboard;
        let line = Rc::clone(&self.command_stops.line);
        crate::interaction::focus_reported(controls, move |focused| {
            // The button is asked in every frame its line is in view.
            if !heard {
                line.seen.set(true);
            }
            let held = focused.is_some();
            (heard && held != known).then(|| action(Action::CommandStopKeyboard(target, held)))
        })
    }

    /// The provider kept the command of `item` running, which the composer
    /// says for as long as it does. Of one that had ended by then there is
    /// nothing to say: that is what was asked for.
    pub(super) fn command_not_stopped(&mut self, item: &str, reason: &str) {
        if reason == chat::NOT_RUNNING {
            return;
        }
        self.command_stops.forget(item);
        let command = self.note_name(item).unwrap_or_else(|| "The command".into());
        let reason = refused::sentence(reason);
        self.note_command_left(item, format!("{command} wasn't stopped: {reason}"));
    }

    /// What a note calls the command of `item`, if it has a name.
    fn note_name(&self, item: &str) -> Option<String> {
        self.left_running(item)
            .filter(|task| !task.label.is_empty())
            .map(|task| Self::short_description(&task.label, NAMED_CHARS))
    }

    fn note_command_left(&mut self, item: &str, note: String) {
        self.command_stops.refused = Some(item.to_owned());
        self.note_while(composer_note::Cause::CommandLeftRunning, note);
    }

    /// Whether the command last said not to have been stopped still runs.
    pub(super) fn refused_command_runs(&self) -> bool {
        self.command_stops
            .refused
            .as_deref()
            .is_some_and(|item| self.left_running(item).is_some())
    }

    /// Lets go of the stops of commands that have ended, and says why the
    /// provider refused one asked for here.
    pub(super) fn settle_command_stops(&mut self) {
        if self.command_stops.menu && self.stoppable_commands().len() < 2 {
            self.command_stops.menu = false;
        }
        if self.command_stops.asked.is_empty() {
            return;
        }
        let snapshot = &self.snapshot;
        self.command_stops.asked.retain(|asked| {
            let left = &snapshot.left_running.listed;
            left.iter()
                .any(|task| task.item.as_ref() == Some(&asked.item))
        });
        let refused = snapshot.unstopped.clone().filter(|failed| {
            self.command_stops.asked.iter().any(|asked| {
                asked.item == failed.item && asked.failed_before.as_ref() != Some(failed)
            })
        });
        if let Some(failed) = refused {
            self.command_not_stopped(&failed.item, &failed.reason);
        }
    }
}

fn stop_choice_control(item: &str) -> String {
    format!("stop-command.{item}")
}

/// What a command is called where it is offered to be stopped.
fn called(task: &LeftRunning) -> &str {
    match task.label.as_str() {
        "" => "the command",
        label => label,
    }
}

fn stop_name(command: &str, stopping: bool) -> String {
    let doing = if stopping { "Stopping" } else { "Stop" };
    format!("{doing} {command}")
}

/// A label keeps its own ink, so the button's disabled style can't dim it.
fn disabled_text(theme: &cosmic::Theme) -> iced::widget::text::Style {
    iced::widget::text::Style {
        color: Some(design::disabled_color(theme)),
        ..Default::default()
    }
}

/// `row`, with `stop` kept in sight at its end however long its words are.
pub(super) fn beside_stop<'a>(
    row: Element<'a, Message>,
    stop: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let Some(stop) = stop else {
        return row;
    };
    widget::row::with_children(vec![
        widget::container(row).width(Length::Fill).into(),
        stop,
    ])
    .spacing(step::GAP_XS)
    .align_y(Alignment::Center)
    .width(Length::Fill)
    .into()
}

impl Cagents {
    /// Has the provider stop the command of `item`. Pressed again meanwhile,
    /// or for a command that has just ended, there is nothing more to ask.
    pub(super) fn stop_command(&mut self, target: Target, item: String) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.command_stops.stopping(&item) || runtime.left_running(&item).is_none() {
            return Task::none();
        }
        let at = Instant::now();
        let sent = runtime.next_command;
        runtime.command_stops.asked.push(Asked {
            item: item.clone(),
            at,
            failed_before: runtime.snapshot.unstopped.clone(),
        });
        let task = self.chat_send(
            target,
            Command::StopBackground { item: item.clone() },
            false,
        );
        // One that couldn't go is said at the composer, and offered again.
        if let Some(runtime) = self.chat_runtime_mut(target)
            && runtime.next_command == sent
        {
            runtime.command_stops.forget(&item);
            return task;
        }
        let overdue = cosmic::task::future(async move {
            tokio::time::sleep(PATIENCE).await;
            Message::ChatUi(Action::CommandStopOverdue(target, at))
        });
        Task::batch([task, overdue])
    }

    /// The stop asked for `at` that time has gone unanswered, so it is
    /// offered again.
    pub(super) fn command_stop_overdue(&mut self, target: Target, at: Instant) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        let asked = &mut runtime.command_stops.asked;
        let Some(index) = asked.iter().position(|asked| asked.at == at) else {
            return;
        };
        let item = asked.remove(index).item;
        let provider = runtime.session.launch.provider.label();
        let command = runtime
            .note_name(&item)
            .unwrap_or_else(|| "the command".into());
        runtime.note_command_left(
            &item,
            format!("{provider} hasn't said that {command} stopped. It's still listed as running."),
        );
    }

    /// Opens or closes the menu of commands to stop. Opened with a key, the
    /// keyboard goes to its first command.
    pub(super) fn show_command_stops(&mut self, target: Target, open: bool) -> Task<Message> {
        if open {
            self.dismiss_chat_picker();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.command_stops.menu = open && runtime.stoppable_commands().len() > 1;
        if !runtime.command_stops.menu {
            return Task::none();
        }
        runtime.picker_opener = None;
        crate::ui_controls::enter_popover(card_control_id(target.card, MENU))
            .map(cosmic::Action::App)
    }

    /// Closes the menu whose line left the view: Escape would go to a menu
    /// nobody sees, and back to a Stop that isn't drawn. The keyboard, if the
    /// menu had it, goes to the message box.
    pub(super) fn command_stops_out_of_sight(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let stops = &mut runtime.command_stops;
        if !std::mem::take(&mut stops.menu) || !std::mem::take(&mut stops.keyboard) {
            return Task::none();
        }
        self.key_goes_to_composer(target.card)
    }

    /// Keeps the keyboard in reach once a command ended and took the control
    /// it was on: it goes to what is left in the menu, or to Stop, or once
    /// nothing is left to stop to the message box. The pointer, and a reader
    /// who is elsewhere by now, are left alone.
    pub(super) fn keep_stop_keyboard(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.command_stops.keyboard {
            return Task::none();
        }
        let gone = runtime.stoppable_commands().is_empty();
        if gone {
            runtime.command_stops.keyboard = false;
        }
        if crate::interaction::pointer_pressed_last() || !self.card_holds_keyboard(target.card) {
            return Task::none();
        }
        if gone {
            // The key pressed again just then sends no draft.
            self.rest_composer_of(target.card);
        }
        crate::ui_controls::keep_keyboard(
            card_control_id(target.card, STOP_CONTROL),
            self.card_keyboard_focus(target.card),
        )
        .map(cosmic::Action::App)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{
        a11y_nodes, button_bounds, coded_key, laid_out, mounted_chat, said,
    };
    use super::super::tests::{chat_runtime, republish, settle};
    use super::*;
    use crate::agent::background::Tasks;
    use iced::advanced::widget::{Operation, operation};
    use iced::futures::{FutureExt as _, StreamExt as _};
    use iced::runtime::user_interface::{Cache, UserInterface};

    fn command_row(id: &str, command: &str) -> chat::Item {
        chat::Item {
            id: id.into(),
            role: chat::Role::Assistant,
            at: None,
            started_at: None,
            content: ItemContent::Command {
                label: command.into(),
                command: command.into(),
                working_directory: "/project".into(),
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Succeeded,
                exit_code: Some(0),
                duration_ms: Some(1000),
                output: "started".into(),
            },
        }
    }

    /// Publishes what `edit` changes, as the app hears of it.
    fn publish(
        app: &mut Cagents,
        target: Target,
        handle: &ClientHandle,
        edit: impl FnOnce(&mut Snapshot),
    ) {
        republish(handle, edit);
        drop(app.handle_chat_ui(Action::Wake(target, Wake::Changed)));
    }

    /// A finished chat whose agent left each of `commands` running, on the
    /// row of the same id, and then replied.
    fn left_running(commands: &[(&str, &str)]) -> (Cagents, Target, Arc<ClientHandle>) {
        left_running_after(Vec::new(), commands)
    }

    /// The same, in a conversation that began with `earlier`.
    fn left_running_after(
        earlier: Vec<chat::Item>,
        commands: &[(&str, &str)],
    ) -> (Cagents, Target, Arc<ClientHandle>) {
        let rows: Vec<_> = earlier
            .into_iter()
            .chain(
                commands
                    .iter()
                    .map(|(id, command)| command_row(id, command)),
            )
            .chain([said("reply", chat::Role::Assistant, "It is up.")])
            .collect();
        let (mut app, target, handle) = mounted_chat(&rows);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.capabilities.stops_background = true;
            snapshot.left_running = Tasks::new(
                commands
                    .iter()
                    .map(|(id, command)| LeftRunning::new(Some((*id).into()), command, true)),
            );
        });
        (app, target, handle)
    }

    fn a11y(element: &mut Element<'_, Message>, width: f32) -> iced_accessibility::A11yTree {
        let renderer = crate::app::tests::headless_renderer();
        let (tree, node) = laid_out(element, &renderer, iced::Size::new(width, 720.0));
        element.as_widget().a11y_nodes(
            iced::advanced::Layout::new(&node),
            &tree,
            iced::mouse::Cursor::Unavailable,
        )
    }

    /// The stop buttons in `tree`, by name, and whether each can be
    /// pressed.
    fn stops_in(tree: &iced_accessibility::A11yTree) -> Vec<(String, bool)> {
        a11y_nodes(tree)
            .map(iced_accessibility::A11yNode::node)
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .filter_map(|node| Some((node.label()?.to_owned(), !node.is_disabled())))
            .filter(|(name, _)| name.starts_with("Stop"))
            .collect()
    }

    fn chat_stops(app: &Cagents, target: Target) -> Vec<(String, bool)> {
        stops_in(&a11y(&mut app.chat_view(target.card), 620.0))
    }

    fn stop(app: &mut Cagents, target: Target, item: &str) {
        drop(app.handle_chat_ui(Action::Command(
            target,
            Command::StopBackground { item: item.into() },
        )));
    }

    fn note(app: &Cagents, target: Target) -> Option<&str> {
        chat_runtime(app, target.card).composer_note()
    }

    #[test]
    fn a_command_left_running_is_stopped_from_the_closing_line() {
        let (mut app, target, handle) = left_running(&[("server", "npm run dev")]);
        assert_eq!(
            chat_stops(&app, target),
            [("Stop npm run dev".to_owned(), true)]
        );
        stop(&mut app, target, "server");
        // The transcript already drawn shows the press.
        let stopping = [("Stopping npm run dev".to_owned(), false)];
        assert_eq!(chat_stops(&app, target), stopping);
        let sent = chat_runtime(&app, target.card).next_command;
        stop(&mut app, target, "server");
        assert_eq!(chat_runtime(&app, target.card).next_command, sent);
        assert_eq!(note(&app, target), None);
        // The provider takes the request; only its list says it is done.
        settle(&mut app, target.card, Ok(()));
        assert_eq!(chat_stops(&app, target), stopping);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = Tasks::default();
        });
        assert!(chat_stops(&app, target).is_empty());
        assert!(
            chat_runtime(&app, target.card)
                .command_stops
                .asked
                .is_empty()
        );
        assert_eq!(note(&app, target), None);
    }

    #[test]
    fn stop_is_offered_only_where_it_can_be_carried_out() {
        let edits: [fn(&mut Snapshot); 5] = [
            |snapshot| snapshot.capabilities.stops_background = false,
            |snapshot| snapshot.busy = true,
            |snapshot| snapshot.read_only_reason = Some("Only its history is open".into()),
            |snapshot| snapshot.left_running.listed[0].item = None,
            |snapshot| snapshot.left_running.listed[0].command = false,
        ];
        for (nth, edit) in edits.into_iter().enumerate() {
            let (mut app, target, handle) = left_running(&[("server", "npm run dev")]);
            assert!(chat_runtime(&app, target.card).closing_stop().is_some());
            publish(&mut app, target, &handle, edit);
            let runtime = chat_runtime(&app, target.card);
            assert!(runtime.closing_stop().is_none(), "edit {nth}");
        }
        let (mut app, target, _handle) = left_running(&[("server", "npm run dev")]);
        let runtime = app.chat_runtime_mut(target).unwrap();
        runtime.set_disconnected(true);
        assert!(runtime.closing_stop().is_none());
    }

    /// The pane with the keyboard, a frame at a time.
    struct Pane {
        app: Cagents,
        target: Target,
        handle: Arc<ClientHandle>,
        cache: Cache,
        /// The stop buttons of the last frame, its menu's included, in the
        /// order of their names.
        stops: Vec<(String, bool)>,
        focused: Option<widget::Id>,
    }

    #[derive(Default)]
    struct Focused(Option<widget::Id>);

    impl Operation for Focused {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn focusable(
            &mut self,
            id: Option<&widget::Id>,
            _bounds: iced::Rectangle,
            state: &mut dyn operation::Focusable,
        ) {
            if state.is_focused() {
                self.0 = id.cloned();
            }
        }
    }

    impl Pane {
        fn left_running(commands: &[(&str, &str)]) -> Self {
            Self::new(left_running(commands))
        }

        fn new((mut app, target, handle): (Cagents, Target, Arc<ClientHandle>)) -> Self {
            app.workspace.resize_viewport(1280.0);
            assert!(app.card_holds_keyboard(target.card));
            Self {
                app,
                target,
                handle,
                cache: Cache::new(),
                stops: Vec::new(),
                focused: None,
            }
        }

        fn control(&self, name: &str) -> widget::Id {
            card_control_id(self.target.card, name)
        }

        /// Draws the pane, moves the keyboard as `task` does, and then has it
        /// hear `key`. What that does is the task for the next frame.
        fn frame(&mut self, task: Task<Message>, key: Option<keyboard::Event>) -> Task<Message> {
            let key = key.map(iced::Event::Keyboard);
            self.frame_with(task, key, iced::mouse::Cursor::Unavailable)
        }

        fn frame_with(
            &mut self,
            task: Task<Message>,
            event: Option<iced::Event>,
            cursor: iced::mouse::Cursor,
        ) -> Task<Message> {
            let mut renderer = crate::app::tests::headless_renderer();
            let mut ui = UserInterface::build(
                self.app.chat_view(self.target.card),
                iced::Size::new(900.0, 900.0),
                std::mem::take(&mut self.cache),
                &mut renderer,
            );
            let mut steps = iced::runtime::task::into_stream(task);
            while let Some(steps) = &mut steps
                && let Some(Some(step)) = steps.next().now_or_never()
            {
                let iced::runtime::Action::Widget(mut walk) = step else {
                    continue;
                };
                loop {
                    ui.operate(&renderer, walk.as_mut());
                    match walk.finish() {
                        operation::Outcome::Chain(next) => walk = next,
                        _ => break,
                    }
                }
            }
            // A frame says where the keyboard is before the event.
            let redraw = iced::window::Event::RedrawRequested(Instant::now());
            let events: Vec<_> = std::iter::once(iced::Event::Window(redraw))
                .chain(event)
                .collect();
            let mut messages = Vec::new();
            let _ = ui.update(
                &events,
                cursor,
                &mut renderer,
                &mut iced::advanced::clipboard::Null,
                &mut messages,
            );
            ui.draw(
                &mut renderer,
                &cosmic::theme::active(),
                &iced::advanced::renderer::Style::default(),
                iced::mouse::Cursor::Unavailable,
            );
            self.stops = stops_in(&ui.a11y_nodes(iced::mouse::Cursor::Unavailable));
            self.stops.sort();
            let mut focused = Focused::default();
            ui.operate(&renderer, &mut focused);
            self.focused = focused.0;
            self.cache = ui.into_cache();
            let tasks: Vec<_> = messages
                .into_iter()
                .filter_map(|message| match message {
                    Message::ChatUi(action) => Some(self.app.handle_chat_ui(action)),
                    _ => None,
                })
                .collect();
            Task::batch(tasks)
        }

        /// Puts the keyboard on `control`, and has the chat hear that it is.
        fn focus(&mut self, control: widget::Id) {
            let task = iced::widget::operation::focus(control).map(cosmic::Action::App);
            drop(self.frame(task, None));
        }

        fn enter(&mut self) -> Task<Message> {
            let key = coded_key(keyboard::key::Named::Enter, keyboard::key::Code::Enter);
            self.frame(Task::none(), Some(key))
        }

        /// Turns the wheel over the conversation, up to its start.
        fn wheel_to_start(&mut self) {
            let wheel = iced::mouse::Event::WheelScrolled {
                delta: iced::mouse::ScrollDelta::Pixels {
                    x: 0.0,
                    y: 100_000.0,
                },
            };
            let over = iced::mouse::Cursor::Available(iced::Point::new(450.0, 200.0));
            drop(self.frame_with(Task::none(), Some(iced::Event::Mouse(wheel)), over));
        }

        /// The commands of these rows are all that still runs, as the app
        /// hears of it, and the frame after.
        fn still_running(&mut self, items: &[&str]) {
            republish(&self.handle, |snapshot| {
                snapshot.left_running.listed.retain(|task| {
                    let item = task.item.as_deref();
                    item.is_some_and(|item| items.contains(&item))
                });
            });
            let runtime = self.app.chat_runtime_mut(self.target).unwrap();
            runtime.refresh();
            runtime.settle_command_stops();
            let task = self.app.keep_stop_keyboard(self.target);
            drop(self.frame(task, None));
        }

        fn shows(&self, stops: &[(&str, bool)]) {
            let shown: Vec<_> = self
                .stops
                .iter()
                .map(|(name, enabled)| (name.as_str(), *enabled))
                .collect();
            assert_eq!(shown, stops);
        }
    }

    /// The steps are folded behind the reply, so Stop is on the closing line
    /// alone, and asks which command it is for.
    #[test]
    fn several_commands_are_stopped_from_the_menu_of_the_closing_line() {
        let mut pane = Pane::left_running(&[("server", "npm run dev"), ("watch", "cargo watch")]);
        let (stop, composer) = (pane.control(STOP_CONTROL), pane.control("chat-composer"));
        pane.focus(stop.clone());
        pane.shows(&[("Stop a command", true)]);
        let opened = pane.enter();
        drop(pane.frame(opened, None));
        pane.shows(&[
            ("Stop a command", true),
            ("Stop cargo watch", true),
            ("Stop npm run dev", true),
        ]);
        let server = pane.control(&stop_choice_control("server"));
        assert_eq!(pane.focused.as_ref(), Some(&server));

        // The one chosen shows it, and keeps the keyboard.
        drop(pane.enter());
        drop(pane.frame(Task::none(), None));
        pane.shows(&[
            ("Stop a command", true),
            ("Stop cargo watch", true),
            ("Stopping npm run dev", false),
        ]);
        assert_eq!(pane.focused.as_ref(), Some(&server));

        // With one left there is nothing to choose.
        pane.still_running(&["watch"]);
        pane.shows(&[("Stop cargo watch", true)]);
        assert_eq!(pane.focused.as_ref(), Some(&stop));
        drop(pane.enter());
        drop(pane.frame(Task::none(), None));
        pane.shows(&[("Stopping cargo watch", false)]);
        assert_eq!(pane.focused.as_ref(), Some(&stop), "it stays a Tab stop");
        pane.still_running(&[]);
        pane.shows(&[]);
        assert_eq!(pane.focused.as_ref(), Some(&composer));
    }

    /// A reader who stopped it with the pointer, or has gone on to something
    /// else, keeps the keyboard where it is.
    #[test]
    fn a_stop_without_the_keyboard_moves_none() {
        let mut pane = Pane::left_running(&[("server", "npm run dev")]);
        drop(pane.frame(Task::none(), None));
        stop(&mut pane.app, pane.target, "server");
        pane.still_running(&[]);
        assert_eq!(pane.focused, None);
    }

    #[test]
    fn escape_closes_the_menu_back_to_stop() {
        let mut pane = Pane::left_running(&[("server", "npm run dev"), ("watch", "cargo watch")]);
        let stop = pane.control(STOP_CONTROL);
        pane.focus(stop.clone());
        let opened = pane.enter();
        let escape = coded_key(keyboard::key::Named::Escape, keyboard::key::Code::Escape);
        let closed = pane.frame(opened, Some(escape));
        assert!(!chat_runtime(&pane.app, pane.target.card).has_open_menu());
        drop(pane.frame(closed, None));
        pane.shows(&[("Stop a command", true)]);
        assert_eq!(pane.focused.as_ref(), Some(&stop));
    }

    #[test]
    fn the_arrow_keys_move_through_the_menu() {
        use keyboard::key::{Code, Named};
        let mut pane = Pane::left_running(&[("server", "npm run dev"), ("watch", "cargo watch")]);
        pane.focus(pane.control(STOP_CONTROL));
        let opened = pane.enter();
        drop(pane.frame(opened, None));
        for (key, code, on) in [
            (Named::ArrowDown, Code::ArrowDown, "watch"),
            (Named::ArrowUp, Code::ArrowUp, "server"),
            (Named::End, Code::End, "watch"),
        ] {
            drop(pane.frame(Task::none(), Some(coded_key(key, code))));
            let command = pane.control(&stop_choice_control(on));
            assert_eq!(pane.focused, Some(command), "{key:?}");
        }
    }

    /// Escape would otherwise go to a menu that nobody sees.
    #[test]
    fn the_menu_closes_once_its_line_is_scrolled_out_of_view() {
        let earlier = (0..60)
            .map(|nth| match nth % 2 {
                0 => said(&format!("ask-{nth}"), chat::Role::User, "Go on"),
                _ => said(&format!("say-{nth}"), chat::Role::Assistant, "Done"),
            })
            .collect();
        let commands = [("server", "npm run dev"), ("watch", "cargo watch")];
        let mut pane = Pane::new(left_running_after(earlier, &commands));
        pane.focus(pane.control(STOP_CONTROL));
        let opened = pane.enter();
        drop(pane.frame(opened, None));
        assert_eq!(pane.stops.len(), 3, "the menu is open");
        drop(pane.frame(Task::none(), None));
        assert!(chat_runtime(&pane.app, pane.target.card).has_open_menu());

        pane.wheel_to_start();
        let gone = pane.frame(Task::none(), None);
        assert!(!chat_runtime(&pane.app, pane.target.card).has_open_menu());
        drop(pane.frame(gone, None));
        pane.shows(&[]);
        assert_eq!(pane.focused, Some(pane.control("chat-composer")));
    }

    /// Only what can be stopped counts, so the one command beside a monitor
    /// is stopped at once.
    #[test]
    fn a_monitor_beside_the_command_leaves_its_stop() {
        let (mut app, target, handle) = left_running(&[("server", "npm run dev")]);
        publish(&mut app, target, &handle, |snapshot| {
            let monitor = LeftRunning::new(Some("monitor".into()), "CI checks", false);
            snapshot.left_running.listed.insert(0, monitor);
        });
        assert_eq!(
            chat_stops(&app, target),
            [("Stop npm run dev".to_owned(), true)]
        );
    }

    /// A refusal told before the press isn't this press's.
    #[test]
    fn a_refused_stop_says_why_for_as_long_as_the_command_runs() {
        let (mut app, target, handle) = left_running(&[("server", "npm run dev")]);
        let refusal = |attempt| {
            Some(chat::Unstopped {
                item: "server".into(),
                attempt,
                reason: "Permission denied".into(),
            })
        };
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.unstopped = refusal(1);
        });
        assert_eq!(note(&app, target), None, "nothing was asked for here");
        stop(&mut app, target, "server");
        settle(&mut app, target.card, Ok(()));
        publish(&mut app, target, &handle, |_| {});
        assert!(!chat_stops(&app, target)[0].1);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.unstopped = refusal(2);
        });
        assert_eq!(
            note(&app, target),
            Some("npm run dev wasn't stopped: Permission denied.")
        );
        assert!(chat_stops(&app, target)[0].1, "it can be tried again");
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = Tasks::default();
        });
        assert_eq!(note(&app, target), None);
    }

    #[test]
    fn a_stop_the_chat_refuses_is_a_note_and_not_its_failure() {
        let (mut app, target, _handle) = left_running(&[("server", "npm run dev")]);
        stop(&mut app, target, "server");
        settle(&mut app, target.card, Err("Permission denied".into()));
        assert!(chat_runtime(&app, target.card).error.is_none());
        assert_eq!(
            note(&app, target),
            Some("npm run dev wasn't stopped: Permission denied.")
        );
        assert!(chat_stops(&app, target)[0].1);
    }

    /// It ended just before the press arrived, which is what was asked for.
    #[test]
    fn a_stop_of_a_command_that_had_ended_says_nothing() {
        let (mut app, target, handle) = left_running(&[("server", "npm run dev")]);
        stop(&mut app, target, "server");
        settle(&mut app, target.card, Err(chat::NOT_RUNNING.into()));
        assert!(chat_runtime(&app, target.card).error.is_none());
        assert_eq!(note(&app, target), None);
        // Codex says so with its list.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.unstopped = Some(chat::Unstopped {
                item: "server".into(),
                attempt: 1,
                reason: chat::NOT_RUNNING.into(),
            });
        });
        assert_eq!(note(&app, target), None);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = Tasks::default();
        });
        assert_eq!(note(&app, target), None);
        assert!(chat_stops(&app, target).is_empty());
    }

    #[test]
    fn a_refusal_shortens_a_long_command() {
        let command = "npm run dev -- --host 0.0.0.0 --port 4321 --open /projects";
        let (mut app, target, _handle) = left_running(&[("server", command)]);
        stop(&mut app, target, "server");
        settle(&mut app, target.card, Err("Permission denied".into()));
        assert_eq!(
            note(&app, target),
            Some("npm run dev -- --host 0.0.0.0 --port 432… wasn't stopped: Permission denied.")
        );
    }

    #[test]
    fn a_stop_nobody_answers_is_offered_again() {
        let (mut app, target, _handle) = left_running(&[("server", "npm run dev")]);
        stop(&mut app, target, "server");
        settle(
            &mut app,
            target.card,
            Err(chat::failure::COMMAND_UNACKNOWLEDGED.into()),
        );
        assert_eq!(note(&app, target), None, "it may still end");
        assert!(chat_runtime(&app, target.card).error.is_none());
        let at = chat_runtime(&app, target.card).command_stops.asked[0].at;
        drop(app.handle_chat_ui(Action::CommandStopOverdue(target, at)));
        assert_eq!(
            chat_stops(&app, target),
            [("Stop npm run dev".to_owned(), true)]
        );
        assert!(note(&app, target).is_some_and(|note| note.contains("still listed as running")));
    }

    #[test]
    fn a_long_command_leaves_its_stop_in_a_narrow_pane() {
        let command = "npm run dev -- --host 0.0.0.0 --port 4321 ".repeat(3);
        let (app, target, _handle) = left_running(&[("server", &command)]);
        let label = &chat_runtime(&app, target.card).snapshot.left_running.listed[0].label;
        let mut pane = app.chat_view(target.card);
        let bounds = button_bounds(&a11y(&mut pane, 320.0), &format!("Stop {label}"))
            .expect("the button is drawn");
        assert!(bounds.x0 >= 0.0 && bounds.x1 <= 320.0, "{bounds:?}");
        assert!(bounds.x1 - bounds.x0 > 20.0, "{bounds:?}");
    }
}
