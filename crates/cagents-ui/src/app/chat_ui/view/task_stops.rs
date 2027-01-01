//! Stopping one command an agent left running, where the transcript closes
//! with what still runs and in the inspector's Running section. The turn, its
//! other commands and its subagents carry on.

use super::*;

/// How long a command may take to go before its line says that it hasn't.
const STOP_WAIT: Duration = Duration::from_secs(10);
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

/// How one command stands.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app::chat_ui) enum Stand {
    Running,
    Stopping,
    Stopped,
    Refused(String),
    NotYet,
}

/// One command where they are listed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::app::chat_ui) struct TaskLine {
    name: String,
    /// What Stop names, where it can be pressed.
    stop: Option<String>,
    stand: Stand,
}

impl TaskLine {
    pub(in crate::app::chat_ui) fn words(&self) -> String {
        let name = &self.name;
        match &self.stand {
            Stand::Running => name.clone(),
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

/// The same command's Stop in the inspector.
fn inspector_stop_control(item: &str) -> String {
    format!("inspector-stop-task-{item}")
}

/// What closes the transcript while commands run, or since some were stopped.
pub(in crate::app::chat_ui) struct Closing {
    /// The first line's words.
    pub words: String,
    /// The command that line ends with, where it is about no other.
    lead: Option<TaskLine>,
    /// Those with a line of their own beneath it.
    beneath: Vec<TaskLine>,
}

impl Runtime {
    /// The commands the closing line lists one by one: each that still runs,
    /// where the agent can stop one alone, and each the reader stopped.
    /// Empty where there is nothing to stop, and the line names them itself,
    /// and while the agent works, when the line says what it does: one stopped
    /// from the inspector meanwhile says so there.
    pub(in crate::app::chat_ui) fn task_lines(&self) -> Vec<TaskLine> {
        let working = self.snapshot.busy && !self.snapshot.waits_on_background_work();
        if self.disconnected || self.closed_elsewhere || working {
            return Vec::new();
        }
        let mut lines = Vec::new();
        let listed = self.lists_tasks();
        if listed {
            let running = &self.snapshot.left_running.listed;
            lines.extend(running.iter().map(|task| self.task_line(task)));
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

    /// Whether each command that runs has a line of its own where the
    /// transcript closes, rather than being named in its words.
    fn lists_tasks(&self) -> bool {
        self.stops_tasks()
            && self.snapshot.background().is_some()
            && (!self.task_stops.0.is_empty()
                || self
                    .snapshot
                    .left_running
                    .listed
                    .iter()
                    .any(|task| task.item.is_some()))
    }

    /// Whether the agent can stop one command alone.
    fn stops_tasks(&self) -> bool {
        self.handle().is_some_and(|handle| handle.stops_tasks())
    }

    fn task_line(&self, task: &crate::agent::background::Task) -> TaskLine {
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
    }

    /// The closing line's `words` with the commands in `lines` taken out of
    /// them, to be shown one by one. The only one that runs stays on the line
    /// where that says nothing else; `alone` is whether nothing but `words`
    /// is on it.
    pub(in crate::app::chat_ui) fn closing_tasks(
        &self,
        words: String,
        mut lines: Vec<TaskLine>,
        alone: bool,
    ) -> Closing {
        let mut lead = None;
        let words = if let (false, Some(named), Some(background)) = (
            !self.lists_tasks() || lines.is_empty(),
            self.status_background(),
            self.snapshot.background(),
        ) {
            let state = self.snapshot.activity();
            // Those that were stopped come after those that run.
            if alone && words == named && background.tasks.len() == 1 {
                let only = lines.remove(0);
                let words = match only.stand {
                    Stand::Running => background.before_name(state),
                    _ => String::new(),
                };
                lead = Some(only);
                words
            } else {
                words.replacen(&named, &background.heading(state), 1)
            }
        } else {
            if alone && words.is_empty() && !lines.is_empty() {
                lead = Some(lines.remove(0));
            }
            words
        };
        Closing {
            words,
            lead,
            beneath: lines,
        }
    }

    /// `line` with its Stop after its words, out of sight until the pointer
    /// is on the line or the keyboard on Stop.
    fn closing_task<'a>(
        &self,
        before: Option<Element<'a, Message>>,
        line: TaskLine,
    ) -> Element<'a, Message> {
        let said = line.words();
        let refused = matches!(line.stand, Stand::Refused(_));
        let region = crate::ui_controls::hover_reveal::Region::new();
        let words: Element<'a, Message> = match line.stop {
            Some(item) => crate::ui_controls::trailing(
                closing_words(said, refused),
                crate::ui_controls::hover_reveal::reveal(
                    self.stop_button(&line.name, item, stop_task_control)
                        .tip_above(),
                    &region,
                ),
                step::GAP_XS,
            ),
            None if refused => closing_words(said, true),
            // No Stop has a tooltip to name the command in.
            None => closing_words_whole(said),
        };
        let row = widget::row::with_children(before.into_iter().chain([words]).collect::<Vec<_>>())
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill);
        crate::ui_controls::hover_reveal::region(row, &region)
    }

    fn stop_button<'a>(
        &self,
        name: &str,
        item: String,
        control: fn(&str) -> String,
    ) -> crate::ui_controls::IconButton<'a, Message> {
        crate::ui_controls::icon_button(
            Icon::Stop,
            crate::interaction::RichTip::new(format!("Stop {name}")).note(CARRY_ON),
        )
        .dense()
        .id(card_control_id(self.target.card, &control(&item)))
        .on_press(action(Action::StopTask(self.target, item)))
    }

    /// The closing line and, beneath its words, a line for each command with
    /// its own Stop.
    pub(in crate::app::chat_ui) fn closing_tasks_row<'a>(
        &self,
        glyph: TurnStateGlyph,
        closing: Closing,
        failure: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let mut first = vec![turn_state_glyph_view(glyph)];
        if !closing.words.is_empty() {
            first.push(closing_words(closing.words, false));
        }
        first.extend(failure);
        let first = widget::row::with_children(first)
            .spacing(step::GAP_S)
            .align_y(Alignment::Center);
        let more = self.snapshot.left_running.more;
        let mut rows = Vec::with_capacity(closing.beneath.len() + 2);
        rows.push(match closing.lead {
            Some(line) => self.closing_task(Some(first.into()), line),
            None => first.wrap().into(),
        });
        let indent = f32::from(design::LEADING_ICON_SIZE) + step::GAP_S;
        rows.extend(
            closing
                .beneath
                .into_iter()
                .map(|line| self.closing_task(None, line))
                .chain((more > 0).then(|| closing_words(format!("and {more} more"), false)))
                .map(|line| {
                    widget::container(line)
                        .padding(Padding::ZERO.left(indent))
                        .width(Length::Fill)
                        .into()
                }),
        );
        widget::container(widget::column::with_children(rows).spacing(space::XXS))
            .padding([step::GAP_XS as u16, step::TIMELINE_EDGE as u16])
            .width(Length::Fill)
            .into()
    }

    /// Whether the inspector has a Running section: the agent left something
    /// running, whatever else it does.
    pub(in crate::app) fn lists_running(&self) -> bool {
        !self.closed_elsewhere && !self.snapshot.left_running.is_empty()
    }

    /// How many commands and other tasks the Running section lists, and that
    /// in words.
    pub(in crate::app) fn running_listed(&self) -> (usize, String) {
        let background = crate::agent::background::Background {
            tasks: self.snapshot.left_running.clone(),
            ..Default::default()
        };
        (
            background.tasks.len(),
            background.heading(crate::agent::ActivityState::LeftRunning),
        )
    }

    /// The Running section's rows: what each command is called, and Stop over
    /// its end while the pointer is on it or it has focus, where the agent
    /// can stop one alone.
    pub(in crate::app) fn running_view(&self) -> Element<'_, Message> {
        let able = !self.disconnected && self.stops_tasks();
        let fill = crate::ui_controls::RowFill {
            ground: crate::app::pane_inspector::inspector_ground,
            selected: false,
        };
        let row = |content: Element<'static, Message>| {
            widget::container(content)
                .width(Length::Fill)
                .center_y(Length::Fixed(design::ROW_HEIGHT))
                .padding(Padding::ZERO.left(design::list::INSET))
        };
        let listed = &self.snapshot.left_running.listed;
        let more = self.snapshot.left_running.more;
        let mut rows = listed
            .iter()
            .map(|task| {
                let line = self.task_line(task);
                let words = line.words();
                let title = crate::ui_controls::fade_text(words.clone())
                    .class(cosmic::theme::Text::Custom(
                        if matches!(line.stand, Stand::Refused(_)) {
                            design::destructive_text
                        } else {
                            design::timeline_text
                        },
                    ))
                    .width(Length::Fill);
                let region = crate::ui_controls::hover_reveal::Region::new();
                let mut end =
                    crate::ui_controls::row_end(crate::interaction::tooltip(title, words), None);
                if let Some(item) = line.stop.filter(|_| able) {
                    end = end.actions(
                        self.stop_button(&line.name, item, inspector_stop_control),
                        &region,
                        fill,
                    );
                }
                let icon = crate::ui_controls::passive_icon(
                    if task.command {
                        Icon::Terminal
                    } else {
                        Icon::AgentBackground
                    },
                    design::ROW_ICON_SIZE,
                );
                crate::ui_controls::hover_reveal::filled_region(
                    row(widget::row::with_children(vec![icon, end.into()])
                        .spacing(design::list::GAP)
                        .align_y(Alignment::Center)
                        .into()),
                    &region,
                    fill,
                    design::RADIUS_S,
                )
            })
            .collect::<Vec<_>>();
        if more > 0 {
            rows.push(
                row(crate::ui_controls::FadeText::caption(format!("and {more} more")).into())
                    .padding(Padding::ZERO.left(design::list::label_offset()))
                    .into(),
            );
        }
        widget::column::with_children(rows).into()
    }
}

/// Words of the closing line in its ink.
fn closing_words<'a>(words: String, failed: bool) -> Element<'a, Message> {
    let words = words.replace(['\n', '\r'], " ");
    // Why a command couldn't be stopped is there to be read to its end.
    if failed {
        design::transcript(words)
            .class(cosmic::theme::Text::Custom(design::destructive_text))
            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
            .into()
    } else {
        crate::ui_controls::FadeText::transcript(words)
            .class(cosmic::theme::Text::Custom(design::timeline_text))
            .into()
    }
}

/// [`closing_words`] whose tooltip has them whole where the line cuts them
/// short.
fn closing_words_whole<'a>(words: String) -> Element<'a, Message> {
    let cut = std::rc::Rc::new(std::cell::Cell::new(false));
    let shown = crate::ui_controls::FadeText::transcript(words.replace(['\n', '\r'], " "))
        .class(cosmic::theme::Text::Custom(design::timeline_text))
        .reports_cut(cut.clone());
    crate::interaction::tooltip_above_live(
        shown,
        || 0,
        move || {
            if cut.get() {
                words.clone().into()
            } else {
                String::new().into()
            }
        },
    )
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
        // Its Stop goes, and the keyboard goes from there to the composer
        // beneath, not to the next command's Stop: the key pressed twice
        // would stop that too. There it sends no draft either.
        let focus = if crate::interaction::pointer_pressed_last() {
            Task::none()
        } else {
            runtime.rest_composer_keys();
            iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                .map(cosmic::Action::App)
        };
        let overdue = item.clone();
        Task::batch([
            focus,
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

    /// The first line counts the commands and each has a line of its own
    /// beneath it, in a narrow chat too, however long its name.
    #[test]
    fn each_command_has_its_own_line_beneath_the_first() {
        let (mut app, card, target, handle) = left_app(true);
        let name = "n".repeat(120);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[
                (Some("long"), &name),
                (Some("server"), "npm run dev"),
                (Some("log"), "tail -f log"),
            ]);
        });
        let runtime = chat_runtime(&app, card);
        let row = || {
            let (_, words) = runtime.closing_activity(false, None).unwrap();
            let closing = runtime.closing_tasks(words, runtime.task_lines(), true);
            assert_eq!(closing.words, "3 commands still running");
            assert!(closing.lead.is_none());
            runtime.closing_tasks_row(TurnStateGlyph::Icon(Icon::AgentBackground), closing, None)
        };
        let long = format!("Stop {name}");
        let names = [long.as_str(), "Stop npm run dev", "Stop tail -f log"];
        let roomy = stops_in(row(), 10_000.0, &names);
        let narrow = stops_in(row(), 240.0, &names);
        for ((name, whole), (_, bounds)) in roomy.iter().zip(&narrow) {
            assert!(
                bounds.x0 >= 0.0 && bounds.x1 <= 240.0,
                "{name}: {bounds:?} is in the pane"
            );
            assert!(whole.x1 - whole.x0 > 0.0);
            assert!(
                (bounds.x1 - bounds.x0 - (whole.x1 - whole.x0)).abs() < 0.5
                    && (bounds.y1 - bounds.y0 - (whole.y1 - whole.y0)).abs() < 0.5,
                "{name}: {bounds:?} is as large as {whole:?}"
            );
        }
        for pair in narrow.windows(2) {
            assert!(pair[0].1.y1 <= pair[1].1.y0, "{pair:?}");
        }
    }

    /// One command alone is named on the first line, which then says how it
    /// stands instead of that it runs.
    #[test]
    fn the_only_command_is_on_the_first_line() {
        let (mut app, card, target, handle) = left_app(true);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(Some("server"), "npm run dev")]);
        });
        let first = |app: &Cagents, alone| {
            let runtime = chat_runtime(app, card);
            let (_, words) = runtime.closing_activity(false, None).unwrap();
            let closing = runtime.closing_tasks(words, runtime.task_lines(), alone);
            (
                closing.words,
                closing.lead.map(|line| line.words()),
                closing.beneath.len(),
            )
        };
        assert_eq!(
            first(&app, true),
            (
                "Still running:".to_owned(),
                Some("npm run dev".to_owned()),
                0
            )
        );
        assert_eq!(
            first(&app, false),
            ("1 command still running".to_owned(), None, 1),
            "beside a failure it has a line of its own"
        );
        drop(app.handle_chat_ui(Action::StopTask(target, "server".into())));
        assert_eq!(
            first(&app, true),
            (String::new(), Some("Stopping npm run dev…".to_owned()), 0)
        );
    }

    /// A command that is stopping has no Stop whose tooltip names it, so its
    /// line says it whole itself where there is no room for all of it.
    #[test]
    fn a_stopping_command_cut_short_has_its_words_in_a_tooltip() {
        use crate::app::chat_ui::test_support::laid_out;
        use iced::advanced::{Layout, Shell, clipboard};

        let (mut app, card, target, handle) = left_app(true);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = left(&[(
                Some("server"),
                "npm run dev -- --host 0.0.0.0 --port 4173 --strictPort",
            )]);
        });
        drop(app.handle_chat_ui(Action::StopTask(target, "server".into())));
        let runtime = chat_runtime(&app, card);
        let renderer = crate::app::tests::headless_renderer();
        let opens = |width: f32| {
            let (_, words) = runtime.closing_activity(false, None).unwrap();
            let closing = runtime.closing_tasks(words, runtime.task_lines(), true);
            assert!(closing.lead.is_some());
            let mut row = runtime.closing_tasks_row(
                TurnStateGlyph::Icon(Icon::AgentBackground),
                closing,
                None,
            );
            let size = iced::Size::new(width, 200.0);
            let viewport = iced::Rectangle::with_size(size);
            let (mut tree, node) = laid_out(&mut row, &renderer, size);
            // Over the first of the words.
            let cursor =
                iced::mouse::Cursor::Available(iced::Point::new(70.0, node.bounds().center_y()));
            let start = Instant::now();
            for at in [start, start + Duration::from_millis(500)] {
                row.as_widget_mut().update(
                    &mut tree,
                    &iced::Event::Window(iced::window::Event::RedrawRequested(at)),
                    Layout::new(&node),
                    cursor,
                    &renderer,
                    &mut clipboard::Null,
                    &mut Shell::new(&mut Vec::new()),
                    &viewport,
                );
            }
            row.as_widget_mut()
                .overlay(
                    &mut tree,
                    Layout::new(&node),
                    &renderer,
                    &viewport,
                    iced::Vector::ZERO,
                )
                .is_some()
        };
        assert!(opens(160.0));
        assert!(!opens(2_000.0), "it would say again what the line shows");
    }

    /// The inspector lists what runs whatever else the agent does, with a
    /// Stop where the agent can stop one alone.
    #[test]
    fn the_inspector_lists_what_runs() {
        let (mut app, card, target, handle) = left_app(true);
        assert!(chat_runtime(&app, card).lists_running());
        assert_eq!(
            chat_runtime(&app, card).running_listed(),
            (2, "2 commands still running".to_owned())
        );
        let names = ["Stop npm run dev", "Stop tail -f log"];
        let stops = stops_in(chat_runtime(&app, card).running_view(), 240.0, &names);
        assert!(stops[0].1.y1 <= stops[1].1.y0 && stops[0].1.x1 <= 240.0);
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.busy = true;
            snapshot.turn_generation += 1;
        });
        assert!(chat_runtime(&app, card).task_lines().is_empty());
        stops_in(chat_runtime(&app, card).running_view(), 240.0, &names);
        // Stopped from there, the turn's own line stays as it was.
        drop(app.handle_chat_ui(Action::StopTask(target, "server".into())));
        assert!(chat_runtime(&app, card).task_lines().is_empty());
        stops_in(
            chat_runtime(&app, card).running_view(),
            240.0,
            &["Stop tail -f log"],
        );
        // A turn held open only by what runs lists it in the chat too.
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.detail = chat::WAITING_ON_BACKGROUND_WORK.into();
        });
        assert_eq!(
            said(&app, card).last(),
            Some(&("tail -f log".to_owned(), true))
        );
        publish(&mut app, target, &handle, |snapshot| {
            snapshot.left_running = Tasks::default();
        });
        assert!(!chat_runtime(&app, card).lists_running());
    }

    /// Pressed from the keyboard, Stop goes and the keyboard is in the
    /// composer, where the same key pressed twice sends no draft and stops no
    /// other command. A click moves no focus.
    #[test]
    fn the_keyboard_goes_from_a_pressed_stop_to_the_composer() {
        use crate::app::tests::{Keyboard, task_focuses};
        use cosmic::iced::keyboard::key::Named;

        for clicked in [false, true] {
            let (mut app, card, target, _) = left_app(true);
            app.settings.chat_enter_sends = true;
            drop(app.workspace.resize_viewport(1600.0));
            app.chat_runtime_mut(target)
                .unwrap()
                .replace_draft(text_editor::Content::with_text("Half a message"));
            let composer = card_control_id(card, "chat-composer");
            let mut window = Keyboard::new(&mut app);
            if clicked {
                window.click(&composer);
            } else {
                window.press(Named::Shift);
            }
            // Its answer is not waited for: nobody gives one here.
            let stop = window
                .app
                .handle_chat_ui(Action::StopTask(target, "server".into()));
            assert_eq!(task_focuses(stop, &composer).0, !clicked);
            assert_eq!(
                chat_runtime(window.app, card).composer_keys_rest(),
                !clicked
            );
            if clicked {
                continue;
            }

            window.focus(&composer);
            // Space is a character here, and types itself.
            for key in ["Enter", " "] {
                if key == "Enter" {
                    window.press(Named::Enter);
                } else {
                    let (messages, heard) = window.deliver_letter(key);
                    for message in messages.into_iter().chain([heard]) {
                        window.update(message);
                    }
                }
                let runtime = chat_runtime(window.app, card);
                assert_eq!(runtime.composer.text().trim(), "Half a message", "{key:?}");
                assert!(runtime.queued.is_none(), "{key:?}");
                assert!(runtime.commands.is_idle(), "{key:?}");
                assert_eq!(
                    said(window.app, card),
                    lines(&[("Stopping npm run dev…", false), ("tail -f log", true)]),
                    "{key:?}"
                );
            }
        }
    }

    /// Where each Stop named in `names` is in `row`, laid out `width` wide.
    fn stops_in<'n>(
        mut row: Element<'_, Message>,
        width: f32,
        names: &[&'n str],
    ) -> Vec<(&'n str, iced_accessibility::accesskit::Rect)> {
        use crate::app::chat_ui::test_support::{button_bounds, laid_out};
        use iced::advanced::Layout;

        let renderer = crate::app::tests::headless_renderer();
        let (tree, layout) = laid_out(&mut row, &renderer, iced::Size::new(width, 2_000.0));
        let nodes = row.as_widget().a11y_nodes(
            Layout::new(&layout),
            &tree,
            iced::mouse::Cursor::Unavailable,
        );
        names
            .iter()
            .map(|name| {
                let bounds = button_bounds(&nodes, name).unwrap_or_else(|| panic!("{name}"));
                (*name, bounds)
            })
            .collect()
    }
}
