//! Stopping one command an agent left running, on the line that closes the
//! transcript and names what still runs. The turn, its other commands and
//! its subagents carry on.

use super::*;

/// How long a command may take to go before its line says that it hasn't.
const STOP_WAIT: Duration = Duration::from_secs(10);
/// The most of a command's name its line shows; Stop's tooltip has it all.
const NAME_CHARS: usize = 48;
const CARRY_ON: &str = "The chat and everything else it runs carry on";

/// A command the reader pressed Stop for.
struct Asked {
    item: String,
    name: String,
    at: Instant,
    outcome: Option<chat::TaskStop>,
    overdue: bool,
    /// The agent no longer lists it.
    gone: bool,
}

impl Asked {
    /// It ended without this Stop having done it, so nothing is said of it.
    fn ended_by_itself(&self) -> bool {
        self.gone
            && match self.outcome {
                Some(chat::TaskStop::Taken) => false,
                Some(_) => true,
                None => self.overdue,
            }
    }

    fn stand(&self) -> Stand {
        match &self.outcome {
            Some(chat::TaskStop::Taken) if self.gone => Stand::Stopped,
            Some(chat::TaskStop::Refused(reason)) => Stand::Refused(reason.clone()),
            Some(chat::TaskStop::Unanswered) => Stand::NotYet,
            Some(chat::TaskStop::Taken) | None if self.overdue => Stand::NotYet,
            Some(chat::TaskStop::Taken) | None => Stand::Stopping,
        }
    }
}

/// The commands the reader asked to stop since the turn that left them.
#[derive(Default)]
pub(in crate::app::chat_ui) struct TaskStops(Vec<Asked>);

impl TaskStops {
    fn find(&self, item: &str) -> Option<&Asked> {
        self.0.iter().find(|asked| asked.item == item)
    }

    fn press(&mut self, item: String, name: String, at: Instant) {
        self.0.retain(|asked| asked.item != item);
        self.0.push(Asked {
            item,
            name,
            at,
            outcome: None,
            overdue: false,
            gone: false,
        });
    }

    /// Notes what became of the press made `at`, unless it was pressed again.
    fn note(&mut self, item: &str, at: Instant, note: impl FnOnce(&mut Asked)) {
        if let Some(asked) = self
            .0
            .iter_mut()
            .find(|asked| asked.item == item && asked.at == at)
        {
            note(asked);
        }
        self.0.retain(|asked| !asked.ended_by_itself());
    }

    /// Follows what still runs. A new turn starts with nothing said of what
    /// was stopped before it.
    pub(in crate::app::chat_ui) fn follow(&mut self, before: &Snapshot, now: &Snapshot) {
        if self.0.is_empty() {
            return;
        }
        if now.turn_generation != before.turn_generation || (now.busy && !before.busy) {
            self.0.clear();
            return;
        }
        for asked in &mut self.0 {
            asked.gone = !now
                .left_running
                .listed
                .iter()
                .any(|task| task.item.as_ref() == Some(&asked.item));
        }
        self.0.retain(|asked| !asked.ended_by_itself());
    }
}

/// How one command on the closing line stands.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app::chat_ui) enum Stand {
    Running,
    Stopping,
    Stopped,
    Refused(String),
    NotYet,
}

/// One command on the closing line.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app::chat_ui) struct TaskLine {
    name: String,
    /// What Stop names, where it can be pressed.
    stop: Option<String>,
    stand: Stand,
}

impl TaskLine {
    pub(in crate::app::chat_ui) fn words(&self) -> String {
        let mut name = self.name.chars().take(NAME_CHARS).collect::<String>();
        if name.len() < self.name.len() {
            name.push('…');
        }
        match &self.stand {
            Stand::Running => name,
            Stand::Stopping => format!("Stopping {name}…"),
            Stand::Stopped => format!("Stopped {name}"),
            Stand::Refused(reason) => format!("Couldn't stop {name}: {reason}"),
            Stand::NotYet => format!("{name} hasn't stopped yet"),
        }
    }

    #[cfg(test)]
    pub(in crate::app::chat_ui) fn can_stop(&self) -> bool {
        self.stop.is_some()
    }
}

pub(in crate::app::chat_ui) fn stop_task_control(item: &str) -> String {
    format!("chat-stop-task-{item}")
}

impl Runtime {
    /// The commands the closing line lists one by one: each that still runs,
    /// where the agent can stop one alone, and each the reader stopped.
    /// Empty where there is nothing to stop, and the line names them itself.
    pub(in crate::app::chat_ui) fn task_lines(&self) -> Vec<TaskLine> {
        let running = &self.snapshot.left_running.listed;
        if self.disconnected
            || self.closed_elsewhere
            || (running.is_empty() && self.task_stops.0.is_empty())
        {
            return Vec::new();
        }
        let able = self.handle().is_some_and(|handle| handle.stops_tasks());
        let mut lines = Vec::new();
        let listed = able
            && self.snapshot.background().is_some()
            && (!self.task_stops.0.is_empty() || running.iter().any(|task| task.item.is_some()));
        if listed {
            lines.extend(running.iter().map(|task| {
                let stand = task
                    .item
                    .as_deref()
                    .and_then(|item| self.task_stops.find(item))
                    .map_or(Stand::Running, Asked::stand);
                TaskLine {
                    name: task_name(task),
                    stop: task
                        .item
                        .clone()
                        .filter(|_| !matches!(stand, Stand::Stopping)),
                    stand,
                }
            }));
        }
        lines.extend(
            self.task_stops
                .0
                .iter()
                .filter(|asked| asked.gone || !listed)
                .map(|asked| TaskLine {
                    name: asked.name.clone(),
                    stop: None,
                    stand: asked.stand(),
                }),
        );
        lines
    }

    /// `words` without the commands that stand beside them in `lines`.
    pub(in crate::app::chat_ui) fn words_beside(
        &self,
        words: String,
        lines: &[TaskLine],
    ) -> String {
        if lines.is_empty() {
            return words;
        }
        let (Some(named), Some(background)) =
            (self.status_background(), self.snapshot.background())
        else {
            return words;
        };
        let headline =
            background.headline(self.snapshot.activity(), chat::now_ms().unwrap_or_default());
        match words.strip_suffix(named.as_str()) {
            Some(before) => format!("{before}{headline}:"),
            None => words.replacen(&named, &headline, 1),
        }
    }

    /// The closing line with its commands beside its words, each with its
    /// own Stop. It wraps, so that a narrow chat reaches every one.
    pub(in crate::app::chat_ui) fn closing_tasks_row<'a>(
        &self,
        glyph: TurnStateGlyph,
        words: String,
        failure: Option<Element<'a, Message>>,
        lines: Vec<TaskLine>,
    ) -> Element<'a, Message> {
        let text = |words: String, failed: bool| -> Element<'a, Message> {
            design::transcript(words.replace(['\n', '\r'], " "))
                .class(cosmic::theme::Text::Custom(if failed {
                    design::destructive_text
                } else {
                    design::timeline_text
                }))
                .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                .into()
        };
        let mut cells = vec![turn_state_glyph_view(glyph)];
        if !words.is_empty() {
            cells.push(text(words, false));
        }
        cells.extend(failure);
        for line in lines {
            let words = text(line.words(), matches!(line.stand, Stand::Refused(_)));
            let Some(item) = line.stop else {
                cells.push(words);
                continue;
            };
            let name = format!("Stop {}", line.name);
            let stop = crate::ui_controls::button::quiet("Stop")
                .icon(Icon::Stop)
                .compact()
                .name(name.clone())
                .description(CARRY_ON)
                .id(card_control_id(self.target.card, &stop_task_control(&item)))
                .on_press(action(Action::StopTask(self.target, item)));
            cells.push(
                widget::row::with_children(vec![
                    words,
                    crate::interaction::tooltip_above(
                        stop,
                        crate::interaction::RichTip::new(name).note(CARRY_ON),
                    ),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
            );
        }
        if self.snapshot.left_running.more > 0 {
            cells.push(text(
                format!("and {} more", self.snapshot.left_running.more),
                false,
            ));
        }
        widget::container(
            widget::row::with_children(cells)
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(step::GAP_XS),
        )
        .padding([step::GAP_XS as u16, step::TIMELINE_EDGE as u16])
        .width(Length::Fill)
        .into()
    }
}

/// What the agent called `task`, in full.
fn task_name(task: &crate::agent::background::Task) -> String {
    if !task.label.is_empty() {
        task.label.clone()
    } else if task.command {
        "unnamed command".into()
    } else {
        "unnamed task".into()
    }
}

impl Cagents {
    /// Finds out whether what `target`'s agent left running can be stopped
    /// one by one, once there is something to stop.
    pub(in crate::app::chat_ui) fn ask_stops_left_running(
        &mut self,
        target: Target,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if runtime
            .snapshot
            .left_running
            .listed
            .iter()
            .all(|task| task.item.is_none())
            || !handle.should_ask_stops_tasks()
        {
            return Task::none();
        }
        cosmic::task::future(async move {
            let _ = tokio::task::spawn_blocking(move || handle.ask_stops_tasks()).await;
            Message::ChatUi(Action::TaskStopsKnown(target))
        })
    }

    /// Stops the one command listed as `item`.
    pub(in crate::app::chat_ui) fn stop_left_running(
        &mut self,
        target: Target,
        item: String,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        let Some(name) = runtime
            .snapshot
            .left_running
            .listed
            .iter()
            .find(|task| task.item.as_ref() == Some(&item))
            .map(task_name)
        else {
            return Task::none();
        };
        if runtime
            .task_stops
            .find(&item)
            .is_some_and(|asked| asked.stand() == Stand::Stopping)
        {
            return Task::none();
        }
        let at = Instant::now();
        runtime.task_stops.press(item.clone(), name, at);
        let overdue = item.clone();
        Task::batch([
            cosmic::task::future(async move {
                let asked = item.clone();
                let outcome = tokio::task::spawn_blocking(move || handle.stop_task(asked))
                    .await
                    .unwrap_or(chat::TaskStop::Unanswered);
                Message::ChatUi(Action::TaskStopFinished(target, item, at, outcome))
            }),
            cosmic::task::future(async move {
                tokio::time::sleep(STOP_WAIT).await;
                Message::ChatUi(Action::TaskStopOverdue(target, overdue, at))
            }),
        ])
    }

    pub(in crate::app::chat_ui) fn note_task_stop(
        &mut self,
        target: Target,
        item: &str,
        at: Instant,
        outcome: Option<chat::TaskStop>,
    ) {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.task_stops.note(item, at, |asked| match outcome {
                Some(outcome) => asked.outcome = Some(outcome),
                None => asked.overdue = true,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::background::{Task as Left, Tasks};
    use crate::app::chat_ui::tests::{chat_runtime, live_app_for, publish};

    fn left(items: &[(Option<&str>, &str)]) -> Tasks {
        Tasks::new(
            items
                .iter()
                .map(|(item, label)| Left::new(item.map(str::to_owned), label, true)),
        )
    }

    /// A chat at rest whose agent left a server and a log running, and can
    /// stop one alone where `able`.
    fn left_app(able: bool) -> (Cagents, CardId, Target, Arc<ClientHandle>) {
        let (mut app, card, target) = live_app_for(Provider::Claude, Some("left"));
        let handle = chat_runtime(&app, card).handle().unwrap().clone();
        if able {
            handle.fixture_stops_tasks();
        }
        app.chat_runtime_mut(target)
            .unwrap()
            .set_visible(true)
            .unwrap();
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[
                (Some("server"), "npm run dev"),
                (Some("log"), "tail -f log"),
            ]);
        });
        (app, card, target, handle)
    }

    fn said(app: &Cagents, card: CardId) -> Vec<(String, bool)> {
        chat_runtime(app, card)
            .task_lines()
            .iter()
            .map(|line| (line.words(), line.can_stop()))
            .collect()
    }

    fn lines(expected: &[(&str, bool)]) -> Vec<(String, bool)> {
        expected
            .iter()
            .map(|(words, stop)| ((*words).to_owned(), *stop))
            .collect()
    }

    fn pressed(app: &Cagents, card: CardId, item: &str) -> Instant {
        chat_runtime(app, card).task_stops.find(item).unwrap().at
    }

    #[test]
    fn a_stopped_command_says_it_is_stopping_and_then_that_it_was_stopped() {
        let (mut app, card, target, handle) = left_app(true);
        assert_eq!(
            said(&app, card),
            lines(&[("npm run dev", true), ("tail -f log", true)])
        );
        drop(app.handle_chat_ui(Action::StopTask(target, "server".into())));
        let stopping = lines(&[("Stopping npm run dev…", false), ("tail -f log", true)]);
        assert_eq!(said(&app, card), stopping);
        let at = pressed(&app, card, "server");
        // Taken is not yet ended.
        drop(app.handle_chat_ui(Action::TaskStopFinished(
            target,
            "server".into(),
            at,
            chat::TaskStop::Taken,
        )));
        assert_eq!(said(&app, card), stopping);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(Some("log"), "tail -f log")]);
        });
        assert_eq!(
            said(&app, card),
            lines(&[("tail -f log", true), ("Stopped npm run dev", false)])
        );
        drop(app.handle_chat_ui(Action::TaskStopOverdue(target, "server".into(), at)));
        // The last one gone, what was stopped still closes the chat.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = Tasks::default();
        });
        assert_eq!(
            said(&app, card),
            lines(&[("Stopped npm run dev", false)]),
            "the log ended by itself"
        );
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert!(said(&app, card).is_empty(), "a new turn says nothing of it");
    }

    #[test]
    fn a_stop_that_fails_or_gets_no_answer_says_so_and_can_be_pressed_again() {
        let (mut app, card, target, handle) = left_app(true);
        let stop = |app: &mut Cagents| {
            drop(app.handle_chat_ui(Action::StopTask(target, "server".into())));
            pressed(app, card, "server")
        };
        let finish = |app: &mut Cagents, at, outcome| {
            drop(app.handle_chat_ui(Action::TaskStopFinished(
                target,
                "server".into(),
                at,
                outcome,
            )));
        };
        let server = |app: &Cagents| said(app, card).swap_remove(0);
        let first = stop(&mut app);
        finish(&mut app, first, chat::TaskStop::Refused("no".into()));
        assert_eq!(
            server(&app),
            ("Couldn't stop npm run dev: no".to_owned(), true)
        );

        let not_yet = ("npm run dev hasn't stopped yet".to_owned(), true);
        let second = stop(&mut app);
        assert_eq!(server(&app).0, "Stopping npm run dev…");
        if first != second {
            finish(&mut app, first, chat::TaskStop::Unanswered);
            assert_eq!(server(&app).0, "Stopping npm run dev…", "a late answer");
        }
        drop(app.handle_chat_ui(Action::TaskStopOverdue(target, "server".into(), second)));
        assert_eq!(server(&app), not_yet);
        finish(&mut app, second, chat::TaskStop::Unanswered);
        assert_eq!(server(&app), not_yet);

        // It ended after all, and nobody knows whether this did it.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(Some("log"), "tail -f log")]);
        });
        assert_eq!(said(&app, card), lines(&[("tail -f log", true)]));
    }

    #[test]
    fn a_command_that_cannot_be_stopped_alone_has_no_control() {
        let (app, card, ..) = left_app(false);
        assert!(said(&app, card).is_empty());

        let (mut app, card, target, handle) = left_app(true);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(None, "watch"), (Some("server"), "npm run dev")]);
        });
        assert_eq!(
            said(&app, card),
            lines(&[("watch", false), ("npm run dev", true)])
        );
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(None, "watch")]);
        });
        assert!(said(&app, card).is_empty());
    }

    /// The closing line counts the commands once it lists them, and each
    /// has a Stop of its own, in a narrow chat too.
    #[test]
    fn the_closing_line_lists_each_command_with_its_own_stop() {
        use crate::app::chat_ui::test_support::{button_bounds, laid_out};
        use iced::advanced::Layout;

        let (app, card, ..) = left_app(true);
        let runtime = chat_runtime(&app, card);
        let (_, words) = runtime.closing_activity(false, None).unwrap();
        let lines = runtime.task_lines();
        let words = runtime.words_beside(words, &lines);
        assert_eq!(words, "2 background commands are still running:");
        let mut row = runtime.closing_tasks_row(
            TurnStateGlyph::Icon(Icon::AgentBackground),
            words,
            None,
            lines,
        );
        let renderer = crate::app::tests::headless_renderer();
        let (tree, layout) = laid_out(&mut row, &renderer, iced::Size::new(240.0, 400.0));
        let nodes = row.as_widget().a11y_nodes(
            Layout::new(&layout),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        for name in ["Stop npm run dev", "Stop tail -f log"] {
            let bounds = button_bounds(&nodes, name).unwrap_or_else(|| panic!("{name}"));
            assert!(bounds.x0 >= 0.0 && bounds.x1 <= 240.0, "{bounds:?}");
        }
    }
}
