//! Stopping a command the agent left running, without a word to the agent.
//!
//! The provider ends the command, and only its list of what still runs says
//! that it has. Until then Stop reads as stopping, for as long as an answer
//! can be expected.

use super::*;
use crate::agent::background::Task as LeftRunning;
use std::time::{Duration, Instant};

/// Longer than a provider takes to end a command that has to be made to.
const PATIENCE: Duration = Duration::from_secs(30);
const REASSURANCE: &str = "The chat stays open";

pub(super) fn stop_command_control(item: &str) -> String {
    format!("stop-command.{item}")
}

/// What this window asked to have stopped, each by the row of the command.
#[derive(Debug, Default)]
pub(super) struct CommandStops {
    asked: Vec<Asked>,
    /// The command last said not to have been stopped.
    refused: Option<String>,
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

    /// What the rows and the closing line draw of all this.
    pub(super) fn command_stops_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        if !self.stops_commands() {
            return 0;
        }
        let left = &self.snapshot.left_running;
        let mut hasher = crate::fingerprint::hasher();
        left.len().hash(&mut hasher);
        for task in &left.listed {
            let stopping = task
                .item
                .as_deref()
                .is_some_and(|item| self.command_stops.stopping(item));
            (&task.item, &task.label, task.command, stopping).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// Stop for the one command left running, on the line that names it.
    pub(super) fn closing_stop(&self) -> Option<Element<'static, Message>> {
        let left = &self.snapshot.left_running;
        let task = left.listed.first().filter(|_| left.len() == 1)?;
        self.stop_command_button(task)
    }

    /// Stop for one of several commands left running, on its own row.
    pub(super) fn row_stop(&self, item: &chat::Item) -> Option<Element<'static, Message>> {
        if self.snapshot.left_running.len() < 2 {
            return None;
        }
        self.stop_command_button(self.left_running(&item.id)?)
    }

    fn stop_command_button(&self, task: &LeftRunning) -> Option<Element<'static, Message>> {
        let item = task
            .item
            .as_ref()
            .filter(|_| task.command && self.stops_commands())?;
        let stopping = self.command_stops.stopping(item);
        let command = match task.label.as_str() {
            "" => "the command",
            label => label,
        };
        let (label, name) = if stopping {
            let label =
                design::transcript("Stopping…").class(cosmic::theme::Text::Custom(disabled_text));
            (label, format!("Stopping {command}"))
        } else {
            let label = design::transcript("Stop")
                .class(cosmic::theme::Text::Custom(design::timeline_text));
            (label, format!("Stop {command}"))
        };
        let label = label.wrapping(iced::widget::text::Wrapping::None);
        let press = action(Action::Command(
            self.target,
            Command::StopBackground { item: item.clone() },
        ));
        let button = widget::button::custom(label)
            .name(name.clone())
            .id(card_control_id(
                self.target.card,
                &stop_command_control(item),
            ))
            .class(crate::ui_controls::control_style(false, None))
            .padding(iced::Padding::from([0.0, 4.0]))
            .on_press_maybe((!stopping).then_some(press));
        Some(crate::interaction::tooltip_above(
            button,
            crate::interaction::RichTip::new(name).note(REASSURANCE),
        ))
    }

    /// The provider kept the command of `item` running, which the composer
    /// says for as long as it does.
    pub(super) fn command_not_stopped(&mut self, item: &str, reason: &str) {
        self.command_stops.forget(item);
        let reason = refused::sentence(reason);
        self.note_command_left(item, format!("The command wasn't stopped: {reason}"));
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
        runtime.note_command_left(
            &item,
            format!(
                "{provider} hasn't said that the command stopped. It's still listed as running."
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{a11y_nodes, button_bounds, laid_out, mounted_chat};
    use super::super::tests::{chat_runtime, republish, settle};
    use super::*;
    use crate::agent::background::Tasks;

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
    /// row of the same id.
    fn left_running(commands: &[(&str, &str)]) -> (Cagents, Target, Arc<ClientHandle>) {
        let rows: Vec<_> = commands
            .iter()
            .map(|(id, command)| command_row(id, command))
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

    /// The stop buttons `element` draws, by name, and whether each can be
    /// pressed.
    fn stops(mut element: Element<'_, Message>) -> Vec<(String, bool)> {
        a11y_nodes(&a11y(&mut element, 620.0))
            .map(iced_accessibility::A11yNode::node)
            .filter(|node| node.role() == iced_accessibility::accesskit::Role::Button)
            .filter_map(|node| Some((node.label()?.to_owned(), !node.is_disabled())))
            .filter(|(name, _)| name.starts_with("Stop"))
            .collect()
    }

    fn chat_stops(app: &Cagents, target: Target) -> Vec<(String, bool)> {
        stops(app.chat_view(target.card))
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

    #[test]
    fn several_commands_are_each_stopped_from_their_own_row() {
        let commands = [("server", "npm run dev"), ("watch", "cargo watch")];
        let (mut app, target, _handle) = left_running(&commands);
        stop(&mut app, target, "watch");
        let runtime = chat_runtime(&app, target.card);
        assert!(runtime.closing_stop().is_none());
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        let row = |id: &str, command: &str| {
            let item = command_row(id, command);
            stops(runtime.step_view(&item, &runtime.cache[id], settings))
        };
        assert_eq!(
            row("server", "npm run dev"),
            [("Stop npm run dev".to_owned(), true)]
        );
        assert_eq!(
            row("watch", "cargo watch"),
            [("Stopping cargo watch".to_owned(), false)]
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
            Some("The command wasn't stopped: Permission denied.")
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
        settle(&mut app, target.card, Err(chat::NOT_RUNNING.into()));
        assert!(chat_runtime(&app, target.card).error.is_none());
        assert_eq!(
            note(&app, target),
            Some("The command wasn't stopped: This command is no longer running.")
        );
        assert!(chat_stops(&app, target)[0].1);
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
