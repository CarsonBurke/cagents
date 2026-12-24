//! The shell commands Oh My Pi leaves running past the call that started
//! them.
//!
//! OMP answers such a call at once, with the name of a job, and hands over
//! what the command came to as a message of its own, or in the `hub` call
//! with which the agent waited for the job, looked at it or cancelled it.
//! `abort` spares these commands; the end of OMP's process doesn't.
use super::*;
use crate::agent::background::{Task, Tasks};

/// What a reopened conversation says of a command whose result it never
/// recorded: the process that ran the command is gone, and it with it.
const UNRECORDED: &str =
    "Ran in the background until the session ended. Its result was not recorded.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Running,
    /// It ended, and what it printed may still come.
    Ended,
    Reported,
}

struct Job {
    /// OMP names a later job the same once it has forgotten this one.
    id: String,
    /// The call that started it.
    call: String,
    row: ItemContent,
    stage: Stage,
    /// Read from a conversation an earlier process held.
    saved: bool,
}

/// How a job ended, as far as OMP said.
struct Outcome {
    /// [`ToolStatus::Ended`] where it didn't say how.
    status: ToolStatus,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
    output: Option<String>,
}

impl Job {
    fn item(&self) -> Item {
        deliveries::item(
            format!("tool:{}", self.call),
            Role::Assistant,
            self.row.clone(),
        )
    }

    /// Settles the row, unless what it already shows says as much.
    fn settle(&mut self, outcome: Outcome) -> Option<Item> {
        let reported = outcome.output.is_some();
        match self.stage {
            Stage::Running => {}
            Stage::Ended if reported => {}
            Stage::Ended | Stage::Reported => return None,
        }
        if let Some(status) = self.row.status_mut()
            && (status.is_live() || outcome.status != ToolStatus::Ended)
        {
            *status = outcome.status;
        }
        if let ItemContent::Command {
            exit_code,
            duration_ms,
            ..
        } = &mut self.row
        {
            *exit_code = outcome.exit_code.or(*exit_code);
            *duration_ms = outcome.duration_ms.or(*duration_ms);
        }
        self.stage = Stage::Ended;
        if let Some(told) = outcome.output {
            self.stage = Stage::Reported;
            if let Some(output) = self.output() {
                *output = super::super::terminal_output::display(told);
            }
        }
        Some(self.item())
    }

    /// Whether the row shows `result` as what the command printed.
    fn shows(&self, result: &str) -> bool {
        match &self.row {
            ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => {
                *output == super::super::terminal_output::display(result.into())
            }
            _ => false,
        }
    }

    /// Settles the row of a job that ended without a word.
    fn lose(&mut self) -> Option<Item> {
        if self.stage != Stage::Running {
            return None;
        }
        let status = if self.saved {
            if let Some(output) = self.output() {
                if !output.is_empty() {
                    output.push_str("\n\n");
                }
                output.push_str(UNRECORDED);
            }
            ToolStatus::Stopped
        } else {
            ToolStatus::Ended
        };
        self.settle(Outcome {
            status,
            exit_code: None,
            duration_ms: None,
            output: None,
        })
    }

    fn output(&mut self) -> Option<&mut String> {
        match &mut self.row {
            ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => Some(output),
            _ => None,
        }
    }
}

/// The jobs known of, oldest first.
#[derive(Default)]
pub(super) struct Jobs {
    known: VecDeque<Job>,
    /// Those this process started, set aside while the conversation is read
    /// again until it comes to the call that started each. OMP names jobs
    /// anew, so an earlier one there can go by the name of one of these.
    held: Vec<Job>,
    /// Whether a saved conversation is being read.
    pub(super) replaying: bool,
    changed: bool,
    published: Tasks,
    /// What [`Event::BackgroundCommands`] last said.
    published_commands: Vec<String>,
}

impl Jobs {
    /// The rows that change as `call` leaves job `id` running, shown as `row`.
    fn start(&mut self, id: &str, call: &str, row: ItemContent) -> Vec<Item> {
        if let Some(at) = self
            .held
            .iter()
            .position(|job| job.id == id && job.call == call)
        {
            let job = self.held.remove(at);
            self.known.push_back(job);
        }
        // A call's result comes twice, and in a history read again. The row
        // is told of again, as a frame before it may have shown it running.
        if let Some(job) = self
            .known
            .iter()
            .find(|job| job.id == id && job.call == call)
        {
            return vec![job.item()];
        }
        self.changed = true;
        let mut items = Vec::new();
        if let Some(job) = self.latest(id) {
            items.extend(job.lose());
        }
        let job = Job {
            id: id.into(),
            call: call.into(),
            row,
            stage: Stage::Running,
            saved: self.replaying,
        };
        items.push(job.item());
        self.known.push_back(job);
        // One still running is kept however many there are: OMP bounds those,
        // and nothing else would tell how it ends.
        while self.known.len() > MAX_CALLS
            && let Some(oldest) = self
                .known
                .iter()
                .position(|job| job.stage != Stage::Running)
        {
            self.known.remove(oldest);
        }
        items
    }

    /// The job that goes by `id` now, or did where the conversation being
    /// read has come to.
    fn latest(&mut self, id: &str) -> Option<&mut Job> {
        let held = if self.replaying {
            None
        } else {
            self.held.iter_mut().rfind(|job| job.id == id)
        };
        held.or_else(|| self.known.iter_mut().rfind(|job| job.id == id))
    }

    fn settle(&mut self, id: &str, outcome: Outcome) -> Option<Item> {
        let item = self.latest(id)?.settle(outcome);
        self.changed |= item.is_some();
        item
    }

    /// The rows settled by a message that hands over what jobs came to.
    /// `notices` are the message's own. One leaves out what its command
    /// printed where the command's row shows it, and only names the command,
    /// as Claude's do.
    pub(super) fn delivered(&mut self, message: &Value, notices: &mut [Item]) -> Vec<Item> {
        if text(message, "customType") != "async-result" {
            return Vec::new();
        }
        let Some(jobs) = message["details"]["jobs"].as_array() else {
            return Vec::new();
        };
        let content = content_text(&message["content"]);
        let mut results = deliveries::job_results(&content, jobs).map(Vec::into_iter);
        jobs.iter()
            .enumerate()
            .filter_map(|(index, job)| {
                let id = text(job, "jobId");
                let result = results.as_mut().and_then(Iterator::next);
                let (status, exit_code) =
                    result.map_or((ToolStatus::Ended, None), deliveries::command_outcome);
                let settled = self.settle(
                    id,
                    Outcome {
                        status,
                        exit_code,
                        duration_ms: job["durationMs"].as_u64(),
                        output: result.map(str::to_owned),
                    },
                );
                if let Some(result) = result
                    && self.latest(id).is_some_and(|job| job.shows(result))
                    && let Some(Item {
                        content: ItemContent::Delivery { body, .. },
                        ..
                    }) = notices.get_mut(index)
                {
                    *body = text(job, "label").into();
                }
                settled
            })
            .collect()
    }

    /// The rows settled by a call whose result says where jobs stand. A job
    /// the agent waited for or cancelled this way is told of nowhere else.
    fn reported(&mut self, details: &Value) -> Vec<Item> {
        if self.known.is_empty() && self.held.is_empty() {
            return Vec::new();
        }
        let mut items = Vec::new();
        for job in details["jobs"].as_array().into_iter().flatten() {
            let output = job["resultText"].as_str().or(job["errorText"].as_str());
            let (told, exit_code) =
                output.map_or((ToolStatus::Ended, None), deliveries::command_outcome);
            let status = match text(job, "status") {
                "completed" => ToolStatus::Succeeded,
                "failed" if told == ToolStatus::Stopped => ToolStatus::Stopped,
                "failed" => ToolStatus::Failed,
                "cancelled" => ToolStatus::Stopped,
                _ => continue,
            };
            items.extend(
                self.settle(
                    text(job, "id"),
                    Outcome {
                        status,
                        exit_code: job["exitCode"]
                            .as_i64()
                            .and_then(|code| i32::try_from(code).ok())
                            .or(exit_code),
                        duration_ms: None,
                        output: output.map(str::to_owned),
                    },
                ),
            );
        }
        for job in details["cancelled"].as_array().into_iter().flatten() {
            let status = match text(job, "status") {
                "cancelled" => ToolStatus::Stopped,
                // OMP forgets a job some time after it ended.
                "not_found" => ToolStatus::Ended,
                _ => continue,
            };
            items.extend(self.settle(
                text(job, "id"),
                Outcome {
                    status,
                    exit_code: None,
                    duration_ms: None,
                    output: None,
                },
            ));
        }
        items
    }

    /// The rows of the jobs an earlier process ended with, once the whole
    /// saved conversation is read.
    pub(super) fn replayed(&mut self) -> Vec<Item> {
        // The conversation no longer has the calls of any still set aside.
        self.known.extend(self.held.drain(..));
        self.lose(|job| job.saved)
    }

    /// The rows of what a finished subagent still had running, which OMP
    /// ends with it.
    pub(super) fn end(&mut self) -> Vec<Item> {
        self.lose(|_| true)
    }

    fn lose(&mut self, which: impl Fn(&Job) -> bool) -> Vec<Item> {
        let items: Vec<_> = self
            .known
            .iter_mut()
            .filter(|job| which(job))
            .filter_map(Job::lose)
            .collect();
        self.changed |= !items.is_empty();
        items
    }

    /// Forgets every job, for a conversation OMP left and ended them with.
    pub(super) fn clear(&mut self) {
        self.known.clear();
        self.held.clear();
        self.changed = true;
    }

    /// Forgets what the conversation told, which is to be read again, but not
    /// what this process started: a command it left running still runs.
    pub(super) fn reread(&mut self) {
        self.held
            .extend(self.known.drain(..).filter(|job| !job.saved));
        self.changed = true;
    }

    /// Reports what runs in the background besides subagents, once that
    /// changes.
    pub(super) fn publish(&mut self, step: &mut Step) {
        if !std::mem::take(&mut self.changed) {
            return;
        }
        let tasks: Vec<_> = self
            .held
            .iter()
            .chain(&self.known)
            .filter(|job| job.stage == Stage::Running && !job.saved)
            .map(|job| {
                let command = match &job.row {
                    ItemContent::Command { command, .. } => command.as_str(),
                    _ => "",
                };
                Task::new(Some(format!("tool:{}", job.call)), command, true)
            })
            .collect();
        let commands: Vec<_> = tasks.iter().map(|task| task.label.clone()).collect();
        let tasks = Tasks::new(tasks);
        if tasks != self.published {
            self.published = tasks.clone();
            step.events.push(Event::BackgroundTasks(tasks.len()));
            step.events.push(Event::LeftRunning(tasks));
        }
        if commands != self.published_commands {
            self.published_commands.clone_from(&commands);
            step.events.push(Event::BackgroundCommands(commands));
        }
    }
}

/// The job a call's result says its shell command runs on as.
fn left_running(details: &Value) -> Option<&str> {
    let job = &details["async"];
    (job["type"] == "bash" && job["state"] == "running")
        .then(|| text(job, "jobId"))
        .filter(|id| !id.is_empty())
}

impl Omp {
    /// The rows a finished call changes: its own, and those of the commands
    /// whose end it tells. `result` holds the call's `content` and `details`.
    pub(super) fn finished_call(
        &mut self,
        id: &str,
        name: &str,
        result: &Value,
        status: ToolStatus,
    ) -> Vec<Item> {
        let details = &result["details"];
        let mut output = content_text(&result["content"]);
        if let Some(job) = left_running(details) {
            // What it printed so far is followed by what the model is to do.
            if let Some(told) = output.rfind(&format!("Backgrounded as job {job}")) {
                output.truncate(told);
                output.truncate(output.trim_end().len());
            }
            let row = self.result(id, name, output, &Value::Null, ToolStatus::Running);
            return self.jobs.start(job, id, row);
        }
        if let Some(Called::Write(write)) = self.calls.get_mut(id) {
            let Some(write) = write.take() else {
                return Vec::new();
            };
            let content = write.finished(output, details, status);
            return self.tool_items(id, content, &result["content"]);
        }
        let content = self.result(id, name, output, details, status);
        let mut items = self.tool_items(id, content, &result["content"]);
        items.extend(self.jobs.reported(details));
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What OMP answers a call whose command it leaves running, having
    /// printed `preview` so far.
    fn left(call: &str, job: &str, preview: &str) -> Value {
        let notice = format!(
            "Backgrounded as job {job}; its output is injected into the conversation as a \
             follow-up the moment it finishes. Do NOT poll for it (no `sleep`, `ps`, `pgrep`, \
             `top`, `pidwait`, log tailing): every poll is a wasted turn. Do other work, or end \
             your reply and wait to be woken."
        );
        let text = if preview.is_empty() {
            notice
        } else {
            format!("{preview}\n\n{notice}")
        };
        json!({"role":"toolResult","toolCallId":call,"toolName":"bash","isError":false,
            "content":[{"type":"text","text":text}],"timestamp":3,
            "details":{"async":{"state":"running","jobId":job,"type":"bash"},"timeoutSeconds":300}})
    }
    fn called(call: &str, command: &str) -> Value {
        json!({"role":"assistant","timestamp":2,"content":[
            {"type":"toolCall","id":call,"name":"bash","arguments":{"command":command,"cwd":"/repo"}}
        ]})
    }
    fn delivered(job: &str, command: &str, result: &str) -> Value {
        json!({"role":"custom","customType":"async-result","display":true,"attribution":"agent",
            "timestamp":9,
            "content":format!("<system-notice>\nBackground job {job} has completed. Resume your \
                work using the result below.\n\n{result}\n</system-notice>"),
            "details":{"jobs":[{"jobId":job,"type":"bash","label":command,"durationMs":4200}]}})
    }
    fn hub(details: Value) -> Value {
        json!({"role":"toolResult","toolCallId":"hub","toolName":"hub","isError":false,
            "content":[{"type":"text","text":"## Completed (1)"}],"timestamp":5,"details":details})
    }
    fn end(adapter: &mut Omp, message: Value) -> Step {
        adapter
            .receive(json!({"type":"message_end","message":message}))
            .unwrap()
    }
    /// The state, exit status and output of `call`'s row, where `step` shows it.
    fn row(step: &Step, call: &str) -> Option<(ToolStatus, Option<i32>, String)> {
        let id = format!("tool:{call}");
        step.events.iter().rev().find_map(|event| match event {
            Event::Item(Item {
                id: shown,
                content:
                    ItemContent::Command {
                        status,
                        exit_code,
                        output,
                        ..
                    },
                ..
            }) if *shown == id => Some((*status, *exit_code, output.clone())),
            _ => None,
        })
    }
    fn count(step: &Step) -> Option<usize> {
        step.events.iter().rev().find_map(|event| match event {
            Event::BackgroundTasks(count) => Some(*count),
            _ => None,
        })
    }
    /// An adapter at work whose call `call` left `make check` running.
    fn leaving(call: &str, job: &str, preview: &str) -> (Omp, Step) {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        adapter.activity.start_turn();
        end(&mut adapter, called(call, "make check"));
        let result = left(call, job, preview);
        let step = adapter
            .receive(json!({"type":"tool_execution_end","toolCallId":call,"toolName":"bash",
                "isError":false,"result":{"content":result["content"],"details":result["details"]}}))
            .unwrap();
        end(&mut adapter, result);
        (adapter, step)
    }

    #[test]
    fn a_command_left_running_runs_until_its_result_settles_its_row() {
        let (mut adapter, step) = leaving("call", "bg_1", "compiling");
        assert_eq!(
            row(&step, "call"),
            Some((ToolStatus::Running, None, "compiling".into()))
        );
        assert_eq!(count(&step), Some(1));
        assert!(
            step.events
                .contains(&Event::LeftRunning(Tasks::new([Task::new(
                    Some("tool:call".into()),
                    "make check",
                    true
                )])))
        );
        assert!(
            step.events
                .contains(&Event::BackgroundCommands(vec!["make check".into()]))
        );

        // Neither a stop nor the end of the turn ends it.
        adapter.command(Command::Interrupt).unwrap();
        let ended = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[]}))
            .unwrap();
        assert_eq!((row(&ended, "call"), count(&ended)), (None, None));

        let result = "2 failed\n\nWall time: 4.2 seconds\n\nCommand exited with code 2";
        let told = end(&mut adapter, delivered("bg_1", "make check", result));
        assert_eq!(
            row(&told, "call"),
            Some((ToolStatus::Failed, Some(2), result.into()))
        );
        assert_eq!(count(&told), Some(0));
        assert!(told.events.iter().any(|event| matches!(event,
            Event::Item(Item { content: ItemContent::Delivery { summary, body, .. }, .. })
                if summary == "Background command failed (exit 2)" && body == "make check")));

        // OMP names a later job the same, whose result is its own.
        end(&mut adapter, called("later", "true"));
        let again = end(&mut adapter, left("later", "bg_1", ""));
        assert_eq!(
            row(&again, "later"),
            Some((ToolStatus::Running, None, String::new()))
        );
        let told = end(
            &mut adapter,
            delivered("bg_1", "true", "Wall time: 0.1 seconds"),
        );
        assert_eq!(row(&told, "call"), None);
        assert_eq!(row(&told, "later").unwrap().0, ToolStatus::Succeeded);
    }

    /// OMP delivers no result the agent already took through `hub`.
    #[test]
    fn a_hub_call_settles_the_commands_it_waited_for_or_cancelled() {
        let job = |status: &str| {
            json!({"id":"bg_1","type":"bash","status":status,
            "label":"make check","durationMs":4200})
        };
        let (mut adapter, _) = leaving("call", "bg_1", "");
        let running = end(
            &mut adapter,
            hub(json!({"op":"wait","jobs":[job("running")]})),
        );
        assert_eq!(row(&running, "call"), None);
        let mut failed = job("failed");
        failed["exitCode"] = 2.into();
        // A look at the jobs leaves out what they printed.
        let seen = end(&mut adapter, hub(json!({"op":"jobs","jobs":[failed]})));
        assert_eq!(
            row(&seen, "call"),
            Some((ToolStatus::Failed, Some(2), String::new()))
        );
        assert_eq!(count(&seen), Some(0));
        failed["errorText"] = "2 failed\n\nCommand exited with code 2".into();
        let waited = hub(json!({"op":"wait","jobs":[failed]}));
        assert_eq!(
            row(&end(&mut adapter, waited.clone()), "call"),
            Some((
                ToolStatus::Failed,
                Some(2),
                "2 failed\n\nCommand exited with code 2".into()
            ))
        );
        assert_eq!(row(&end(&mut adapter, waited), "call"), None);

        for (details, status) in [
            (
                json!({"op":"cancel","jobs":[job("cancelled")],
                    "cancelled":[{"id":"bg_1","status":"cancelled"}]}),
                ToolStatus::Stopped,
            ),
            (
                json!({"op":"cancel","jobs":[],"cancelled":[{"id":"bg_1","status":"not_found"}]}),
                ToolStatus::Ended,
            ),
        ] {
            let (mut adapter, _) = leaving("call", "bg_1", "compiling");
            let cancelled = end(&mut adapter, hub(details));
            assert_eq!(
                row(&cancelled, "call"),
                Some((status, None, "compiling".into()))
            );
            assert_eq!(count(&cancelled), Some(0));
        }
    }

    #[test]
    fn a_reopened_conversation_counts_no_command_of_the_process_before() {
        let mut adapter = Omp::default();
        let page = adapter.history_page(None);
        let messages = [
            called("told", "make check"),
            left("told", "bg_1", ""),
            delivered("bg_1", "make check", "Wall time: 4.2 seconds"),
            called("untold", "npm run dev"),
            left("untold", "bg_1", "listening"),
        ];
        let opened = adapter
            .receive(
                json!({"type":"response","id":page["id"],"command":"get_messages_page",
                "success":true,"data":{"messages":messages,"nextCursor":null,"totalMessages":5}}),
            )
            .unwrap();
        assert_eq!(row(&opened, "told").unwrap().0, ToolStatus::Succeeded);
        assert_eq!(
            row(&opened, "untold"),
            Some((
                ToolStatus::Stopped,
                None,
                format!("listening\n\n{UNRECORDED}")
            ))
        );
        assert_eq!(count(&opened), None);
    }

    /// Every conversation's first job is `bg_1`, and so is each that starts
    /// once OMP has forgotten the last.
    #[test]
    fn a_conversation_read_again_keeps_what_still_runs() {
        let (mut adapter, _) = leaving("call", "bg_1", "compiling");
        let told = delivered("bg_1", "true", "Wall time: 0.1 seconds");
        let page = |adapter: &mut Omp, messages: &[Value], next: Option<&str>| {
            let request = adapter.history_page(None);
            adapter
                .receive(
                    json!({"type":"response","id":request["id"],"command":"get_messages_page",
                    "success":true,"data":{"messages":messages,"nextCursor":next,"totalMessages":5}}),
                )
                .unwrap()
        };
        adapter.jobs.reread();
        let first = page(
            &mut adapter,
            &[called("before", "true"), left("before", "bg_1", ""), told],
            Some("next"),
        );
        assert_eq!(row(&first, "before").unwrap().0, ToolStatus::Succeeded);
        assert_eq!((row(&first, "call"), count(&first)), (None, None));
        let last = page(
            &mut adapter,
            &[
                called("call", "make check"),
                left("call", "bg_1", "compiling"),
            ],
            None,
        );
        assert_eq!(row(&last, "call").unwrap().0, ToolStatus::Running);
        assert_eq!(count(&last), None);

        // A look at the jobs told that it ended, and its output is to come.
        let ended = json!({"op":"jobs","jobs":[{"id":"bg_1","type":"bash","status":"completed"}]});
        end(&mut adapter, hub(ended));
        adapter.jobs.reread();
        let again = page(
            &mut adapter,
            &[
                called("call", "make check"),
                left("call", "bg_1", "compiling"),
            ],
            None,
        );
        assert_eq!(
            row(&again, "call"),
            Some((ToolStatus::Succeeded, None, "compiling".into()))
        );
    }

    #[test]
    fn however_many_commands_run_each_is_counted_until_it_ends() {
        let mut jobs = Jobs::default();
        let running = |index: usize| ItemContent::Command {
            label: String::new(),
            command: format!("sleep {index}"),
            working_directory: String::new(),
            action: CommandAction::Run,
            status: ToolStatus::Running,
            exit_code: None,
            duration_ms: None,
            output: String::new(),
        };
        let start = |jobs: &mut Jobs, index: usize| {
            let items = jobs.start(
                &format!("bg_{index}"),
                &format!("call_{index}"),
                running(index),
            );
            assert_eq!(items.len(), 1);
        };
        for index in 0..=MAX_CALLS {
            start(&mut jobs, index);
        }
        let mut step = Step::default();
        jobs.publish(&mut step);
        assert_eq!(count(&step), Some(MAX_CALLS + 1));

        // Room is made of the one that ended, though it isn't the oldest.
        jobs.reported(&json!({"cancelled":[{"id":"bg_5","status":"cancelled"}]}));
        start(&mut jobs, MAX_CALLS + 1);
        let mut step = Step::default();
        jobs.publish(&mut step);
        assert_eq!(count(&step), Some(MAX_CALLS + 1));
        assert_eq!(jobs.known.len(), MAX_CALLS + 1);
        assert!(jobs.known.iter().all(|job| job.id != "bg_5"));
    }

    #[test]
    fn leaving_a_conversation_leaves_nothing_counted() {
        let (mut adapter, _) = leaving("call", "bg_1", "");
        let left = adapter
            .receive(
                json!({"type":"response","id":"branch","command":"branch","success":true,
                "data":{"text":"Check it","cancelled":false}}),
            )
            .unwrap();
        assert_eq!(count(&left), Some(0));
    }

    #[test]
    fn a_command_whose_result_was_cut_off_is_not_said_to_have_gone_through() {
        let outcome = deliveries::command_outcome;
        assert_eq!(
            outcome(
                "line\nline\n\n[Output truncated. Showing first 4,000 characters.]\n\
                 Full output: artifact://3"
            ),
            (ToolStatus::Ended, None)
        );
        assert_eq!(
            outcome(
                "line\n\nWall time: 3 seconds\n\nCommand exited with code 101\n\n\
                 [Showing lines 4-9 of 9. Read artifact://3 for full output]"
            ),
            (ToolStatus::Failed, Some(101))
        );
    }
}
