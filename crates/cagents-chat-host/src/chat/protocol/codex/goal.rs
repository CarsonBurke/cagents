//! `/goal` as Codex's app-server runs it: typed calls on the thread, not text
//! for the model. The rows it writes are the ones other providers' goals get.

use super::*;
use std::time::{Duration, Instant};

const COMMAND: &str = "goal";
/// Codex refuses a longer objective.
const MAX_OBJECTIVE: usize = 4_000;
/// How long an idle Codex is given to begin its goal's next turn, which takes it
/// a moment. One that can't leaves the goal active and says nothing.
const NEXT_TURN_WAIT: Duration = Duration::from_secs(5);
/// How long a stop's pause may go unanswered. Codex takes milliseconds.
const STOP_WAIT: Duration = Duration::from_secs(10);
const STOP_UNANSWERED: &str = "Codex hasn't confirmed that the goal is paused, so it may start working again. Press Stop again if it does.";
const NO_GOAL: &str = "No goal is set. Send /goal followed by what to finish.";

pub(super) fn listed() -> chat::SlashCommand {
    chat::SlashCommand {
        name: COMMAND.into(),
        description: "Give Codex a goal to keep working on; also pause, resume, clear".into(),
    }
}

/// What follows `/goal`, when `text` is that command.
pub(super) fn arguments(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, arguments) = rest.split_at(end);
    name.eq_ignore_ascii_case(COMMAND)
        .then(|| arguments.trim_start())
}

#[derive(Clone)]
enum Call {
    Get,
    Clear,
    Set(String),
    Status(&'static str),
}

impl Call {
    /// Whether it sets Codex to work on the goal.
    fn starts(&self) -> bool {
        matches!(self, Self::Set(_) | Self::Status("active"))
    }
}

/// One typed `/goal`, until Codex answers it.
#[derive(Clone)]
pub(super) struct Request {
    typed: String,
    /// The request the composer's answer is tied to: the first one sent.
    asked: Option<String>,
    /// The model chosen for the next turn goes first, or the goal's turn
    /// misses it.
    model_first: bool,
    /// A stop came while the model was being set, so the goal stays unsent.
    stopped: bool,
    call: Call,
    /// Sent by cagents to go on with a goal that a usage limit stopped, rather
    /// than typed: what the model is told where Codex won't take the goal up.
    instead: Option<String>,
    /// The goal as it was. Codex reports nothing when a call leaves it so.
    before: Option<Goal>,
}

#[derive(Clone, PartialEq, Eq)]
struct Goal {
    objective: String,
    status: String,
}

/// The goal in a Codex frame, `null` where there is none.
fn goal(value: &Value) -> Option<Goal> {
    let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
    value.is_object().then(|| Goal {
        objective: text("objective"),
        status: text("status"),
    })
}

/// How the latest turn began.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Began {
    /// Nothing says yet. A turn refused before it did anything was Codex's
    /// own, since one with a message is known by that.
    #[default]
    Unknown,
    /// With a message.
    Prompted,
    /// By Codex itself, for the goal.
    Itself,
}

/// What a stop does with a turn that begins before Codex answers its pause.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NextTurn {
    /// Ends it, if Codex began it for the goal.
    End,
    /// Leaves it: the stop's interrupt waits for a `turn/start` to name its
    /// turn, and goes by itself.
    Held,
    /// Leaves it: a `/goal` typed since has Codex work on the goal again.
    Wanted,
}

/// The thread's goal as Codex's notifications last told it. An answer can
/// overtake the notifications of the changes before it, so it isn't read here.
#[derive(Default)]
pub(super) struct Goals {
    /// Whether Codex has said anything yet, "no goal" included.
    heard: bool,
    current: Option<Goal>,
    /// The objective a `/goal` here gave, until Codex reports the change.
    asked: Option<String>,
    /// A `/goal` here sets Codex to work, which it has yet to report.
    starting: bool,
    latest_turn: Began,
    /// Since when the goal's next turn may begin.
    next_turn_from: Option<Instant>,
    /// The turn to end once its first item shows that it is the goal's, as a
    /// stop asked before it was known.
    unwanted: Option<String>,
    /// When Codex answered a stop while none of the goal's turns ran. It can
    /// have begun one just before, and announce it only after.
    stopped_at: Option<Instant>,
    /// Rows that arrived before the answer to the `/goal` that caused them.
    held: Vec<Event>,
}

impl Goals {
    /// A thread just started has no goal, and Codex sends no snapshot for it.
    pub(super) fn fresh(&mut self) {
        *self = Self {
            heard: true,
            ..Self::default()
        };
    }

    fn is(&self, status: &str) -> bool {
        self.current
            .as_ref()
            .is_some_and(|goal| goal.status == status)
    }

    /// A message was sent that begins a turn.
    pub(super) fn turn_prompted(&mut self) {
        self.latest_turn = Began::Prompted;
        self.stopped_at = None;
    }

    /// A turn began that no message sent from here is known to have begun. One
    /// from Codex's queue shows as the turn's first item.
    pub(super) fn turn_began(&mut self) {
        self.latest_turn = Began::Unknown;
    }

    /// An item of the latest turn, in the order they came. Codex can compact the
    /// conversation before it takes up the turn's message, so that says nothing.
    pub(super) fn turn_item(&mut self, item: &Value) {
        if self.latest_turn == Began::Unknown && item["type"] != "contextCompaction" {
            self.latest_turn = if item["type"] == "userMessage" {
                Began::Prompted
            } else {
                Began::Itself
            };
        }
    }

    /// No stop is to end the turn under way any more.
    pub(super) fn keep_turn(&mut self) {
        self.unwanted = None;
    }

    /// Whether a turn that the goal began before a stop can still be announced.
    pub(super) fn may_have_begun(&self) -> bool {
        self.stopped_at.is_some_and(|at| at.elapsed() < STOP_WAIT)
    }

    /// Whether Codex would start another turn for the goal by itself.
    fn goes_on(&self) -> bool {
        self.is("active") || self.starting
    }

    /// A turn ended, or the goal was set to go on.
    pub(super) fn expect_turn(&mut self) {
        self.next_turn_from = Some(Instant::now());
    }

    pub(super) fn next_turn_due(&self) -> bool {
        self.goes_on()
            && self
                .next_turn_from
                .is_some_and(|from| from.elapsed() < NEXT_TURN_WAIT)
    }

    /// Whether Codex is known to have no goal it would work on by itself.
    pub(super) fn at_rest(&self) -> bool {
        self.heard && self.asked.is_none() && !self.goes_on()
    }

    /// Takes the goal Codex reports and returns the row that tells it. Usage
    /// updates change nothing a row says.
    fn observe(&mut self, next: Option<Goal>) -> Option<String> {
        let opening = !std::mem::replace(&mut self.heard, true);
        let before = std::mem::replace(&mut self.current, next);
        if before == self.current {
            return None;
        }
        let asked = self.asked.take();
        let starting = std::mem::take(&mut self.starting);
        self.expect_turn();
        let Some(goal) = &self.current else {
            return Some("Goal cleared.".into());
        };
        // Another client had Codex go on since the stop. The report of a
        // `/goal` sent from here before it can come after the stop's answer.
        if goal.status == "active"
            && !starting
            && before.as_ref().is_none_or(|goal| goal.status != "active")
        {
            self.stopped_at = None;
        }
        if opening && goal.status == "complete" {
            return None;
        }
        Some(match before {
            _ if goal.status == "active" && asked.as_ref() == Some(&goal.objective) => {
                "Goal set. Codex will keep working on it.".into()
            }
            Some(before) if before.objective == goal.objective => changed(&goal.status).into(),
            _ => told(goal),
        })
    }
}

fn told(goal: &Goal) -> String {
    let state = match goal.status.as_str() {
        "active" => "under way",
        "paused" => "paused",
        "blocked" => "blocked",
        "usageLimited" => "stopped by a usage limit",
        "budgetLimited" => "stopped by its token budget",
        "complete" => "done",
        _ => "set",
    };
    format!("Goal {state}: {}", goal.objective)
}

fn changed(status: &str) -> &'static str {
    match status {
        "active" => "Goal resumed.",
        "paused" => "Goal paused. Send /goal resume to carry on.",
        "blocked" => {
            "Goal blocked: Codex can't get further by itself. Send /goal resume to try again."
        }
        "usageLimited" => {
            "Goal stopped by a usage limit. Send /goal resume once this account has usage again, or the whole goal after moving to another."
        }
        "budgetLimited" => "Goal stopped: it used up its token budget.",
        "complete" => "Goal done.",
        _ => "Goal updated.",
    }
}

fn reason(error: &Value) -> &str {
    error["message"].as_str().unwrap_or("no reason given")
}

fn has_no_goal(error: &Value) -> bool {
    reason(error).ends_with("no goal exists")
}

fn refusal(error: &Value) -> String {
    if error["code"] == -32601 {
        "This version of Codex has no goals. Update Codex to use /goal.".into()
    } else if reason(error).contains("goals feature is disabled") {
        "Goals are turned off in this account's Codex settings.".into()
    } else if has_no_goal(error) {
        NO_GOAL.into()
    } else {
        format!("{}{}", chat::CODEX_REFUSED_PREFIX, reason(error))
    }
}

fn not_paused(reason: &str) -> Event {
    Event::Error {
        message: format!("Codex couldn't pause the goal, so it may start working again: {reason}"),
        fatal: false,
    }
}

impl Codex {
    fn goal_unanswered(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::Goal(_)))
    }

    /// Runs a typed `/goal`. It needs no idle thread: like Codex's terminal,
    /// it acts on the goal beside whatever turn is under way.
    pub(super) fn goal_command(
        &mut self,
        typed: &str,
        attachments: &[Attachment],
        step: &mut Step,
    ) -> Result<(), String> {
        if !self.direct_input {
            return Err("This Codex thread does not accept direct input".into());
        }
        if !attachments.is_empty() {
            return Err(
                "A goal can't carry attachments. Name the files in the goal instead.".into(),
            );
        }
        if self.goal_unanswered() {
            return Err(
                "Codex is still answering the last /goal. Send this again in a moment.".into(),
            );
        }
        let arguments = arguments(typed).ok_or("Not a /goal command")?;
        let call = match arguments.to_ascii_lowercase().as_str() {
            "" => Call::Get,
            "clear" => Call::Clear,
            "pause" | "resume" if self.goals.is("complete") => {
                return Err("That goal is done. Send /goal followed by a new one.".into());
            }
            "pause" => Call::Status("paused"),
            "resume" => Call::Status("active"),
            "edit" => return Err("Send /goal followed by the whole goal to replace it.".into()),
            _ if arguments.chars().count() > MAX_OBJECTIVE => {
                return Err("A goal can be at most 4,000 characters. \
                    Put the detail in a file and name it in the goal."
                    .into());
            }
            _ => Call::Set(arguments.to_owned()),
        };
        let starts = call.starts();
        let request = Request {
            typed: typed.trim().to_owned(),
            asked: None,
            model_first: self.selection_dirty && call.starts(),
            stopped: false,
            call,
            instead: None,
            before: self.goals.current.clone(),
        };
        let id = self.goal_call(request, step)?;
        if starts {
            self.goals.keep_turn();
            self.goals.stopped_at = None;
            for pending in self.pending.values_mut() {
                if let Pending::GoalStop { next_turn, .. } = pending {
                    *next_turn = NextTurn::Wanted;
                }
            }
        }
        step.prompt_acknowledgement = Some(PromptAcknowledgement::Pending(id));
        Ok(())
    }

    /// Whether `text`, which cagents sends by itself after a usage limit, is to
    /// have the goal go on that the limit stopped in a turn of its own. Only
    /// Codex gives a goal that status, so one that was paused, cleared or
    /// finished since stays as it is.
    pub(super) fn goes_on_with_goal(&self, text: &str) -> bool {
        text == chat::CONTINUE_PAST_LIMIT
            && self.goals.is("usageLimited")
            && self.goals.latest_turn != Began::Prompted
            && self.direct_input
            && !self.activity.is_busy()
            && !self.goal_unanswered()
            // Given up or not, the goal is one the reader stopped, unless they
            // had it go on since.
            && !self.pending.values().any(|pending| {
                matches!(pending, Pending::GoalStop { next_turn, .. }
                    if *next_turn != NextTurn::Wanted)
            })
    }

    /// Sets the goal active again, for Codex to begin its next turn. `text`
    /// would only begin one ordinary turn, with the goal still stopped.
    pub(super) fn go_on_with_goal(&mut self, text: String, step: &mut Step) -> Result<(), String> {
        let request = Request {
            typed: String::new(),
            asked: None,
            model_first: self.selection_dirty,
            stopped: false,
            call: Call::Status("active"),
            instead: Some(text),
            before: self.goals.current.clone(),
        };
        self.goal_call(request, step).map(drop)
    }

    /// Stops what [`Self::go_on_with_goal`] asked for from becoming a turn with
    /// its text. False where nothing is asked.
    pub(super) fn withhold_text_for_goal(&mut self) -> bool {
        let asked = self.pending.values_mut().find_map(|pending| match pending {
            Pending::Goal(request) if request.instead.is_some() => Some(request),
            _ => None,
        });
        asked.map(|request| request.stopped = true).is_some()
    }

    /// Codex's answer to [`Self::go_on_with_goal`]. The row comes with its
    /// notification.
    fn went_on_with_goal(
        &mut self,
        text: String,
        stopped: bool,
        result: Result<(), String>,
        answer: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        // One over its token budget is not taken up either.
        let taken = result.is_ok() && answer["goal"]["status"] == "active";
        step.events.append(&mut self.goals.held);
        if !taken {
            self.goals.starting = false;
            if !stopped && !self.activity.is_busy() {
                if let Err(error) = &result {
                    tracing::debug!(%error, "Codex did not take the goal up again");
                }
                match self.send_prompt(text, Vec::new(), PromptMode::Send, step) {
                    Ok(()) => return Ok(()),
                    Err(message) => step.events.push(Event::Error {
                        message,
                        fatal: false,
                    }),
                }
            }
        }
        // The actor took this for the start of a turn, which Codex announces.
        step.events
            .push(self.activity.status(self.subagent_detail.clone()));
        Ok(())
    }

    fn goal_call(&mut self, request: Request, step: &mut Step) -> Result<String, String> {
        let thread = &self.thread;
        let mut asked = self.goals.asked.clone();
        let origin = if request.instead.is_some() {
            "automatic"
        } else {
            "user"
        };
        let starts = !request.model_first && request.call.starts();
        let (method, params) = if request.model_first {
            (
                "thread/settings/update",
                json!({"threadId":thread,"model":self.selected,"effort":self.reasoning}),
            )
        } else {
            match &request.call {
                Call::Get => ("thread/goal/get", json!({"threadId":thread})),
                Call::Clear => (
                    "thread/goal/clear",
                    json!({"threadId":thread,"origin":"user"}),
                ),
                Call::Set(objective) => {
                    asked = Some(objective.clone());
                    // An explicit null drops an earlier goal's budget.
                    (
                        "thread/goal/set",
                        json!({"threadId":thread,"objective":objective,"status":"active",
                            "tokenBudget":null,"origin":"user"}),
                    )
                }
                Call::Status(status) => (
                    "thread/goal/set",
                    json!({"threadId":thread,"status":status,"origin":origin}),
                ),
            }
        };
        // Evidence that the goal had finished no longer holds.
        self.idle_retirement.refresh_goal();
        self.call(step, method, params, Pending::Goal(request))?;
        self.goals.asked = asked;
        self.goals.starting |= starts;
        if starts {
            self.goals.expect_turn();
        }
        sent_request(step, method)
    }

    pub(super) fn goal_answered(
        &mut self,
        mut request: Request,
        frame: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        let asked = match request.asked.take() {
            Some(asked) => asked,
            None => string(frame, "id")?.to_owned(),
        };
        let result = if let Some(error) = frame.get("error") {
            Err(refusal(error))
        } else if request.stopped {
            Err("Stopped before Codex had the goal. Send it again when you want it.".into())
        } else if request.model_first {
            request.model_first = false;
            request.asked = Some(asked.clone());
            match self.goal_call(request.clone(), step) {
                Ok(_) => return Ok(()),
                Err(message) => Err(message),
            }
        } else {
            Ok(())
        };
        if let Some(text) = request.instead {
            return self.went_on_with_goal(text, request.stopped, result, &frame["result"], step);
        }
        if let Err(message) = &result {
            self.goals.asked = None;
            self.goals.starting = false;
            step.events.push(Event::Error {
                message: message.clone(),
                fatal: false,
            });
        } else {
            let answer = &frame["result"];
            let now = goal(&answer["goal"]);
            let note = match &request.call {
                Call::Get => Some(now.as_ref().map_or_else(|| NO_GOAL.to_owned(), told)),
                Call::Clear => (answer["cleared"] != true).then(|| NO_GOAL.to_owned()),
                Call::Set(_) | Call::Status(_) if now == request.before => {
                    self.goals.asked = None;
                    self.goals.starting = false;
                    now.as_ref().map(told)
                }
                Call::Set(_) | Call::Status(_) => None,
            };
            // The typed row settles the composer's copy, as a sent message's
            // does.
            step.events.push(Event::Item(Item {
                id: format!("codex-goal:{asked}:{}", uuid::Uuid::new_v4()),
                role: Role::User,
                content: ItemContent::Text {
                    text: request.typed,
                    thinking: false,
                    phase: Phase::Final,
                },
                started_at: None,
                at: None,
            }));
            step.events.extend(note.map(session_notice));
        }
        step.events.append(&mut self.goals.held);
        // The actor may have taken this for the start of a turn, and none need
        // follow.
        step.events
            .push(self.activity.status(self.subagent_detail.clone()));
        step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
            request: asked,
            result,
        });
        Ok(())
    }

    /// A goal as Codex reports it: on resume, and whenever anyone, the model
    /// included, changes it. The opening row keeps its ID, so reopening the
    /// chat adds no second one.
    pub(super) fn goal_reported(&mut self, value: &Value, step: &mut Step) {
        let opening = !self.goals.heard;
        let Some(text) = self.goals.observe(goal(value)) else {
            return;
        };
        let mut event = session_notice(text);
        if opening && let Event::Item(item) = &mut event {
            item.id = format!(
                "codex-goal:{}:{}",
                value["createdAt"],
                value["status"].as_str().unwrap_or_default()
            );
        }
        if self.goal_unanswered() {
            self.goals.held.push(event);
        } else {
            step.events.push(event);
        }
    }

    /// Keeps back a goal whose model Codex is still setting.
    fn withhold_goal(&mut self) -> bool {
        let waiting = self.pending.values_mut().find_map(|pending| match pending {
            Pending::Goal(request) if request.model_first => Some(request),
            _ => None,
        });
        if let Some(request) = waiting {
            request.stopped = true;
            true
        } else {
            false
        }
    }

    /// An interrupt that also pauses an active goal, or Codex would start its
    /// next turn at once. Closing the chat sends [`Command::Interrupt`]
    /// itself, and leaves the goal to go on when the chat reopens.
    pub(super) fn stop_with_goal(
        &mut self,
        stopped: Result<Step, String>,
        origin: &'static str,
    ) -> Result<Step, String> {
        let withheld = self.withhold_goal();
        if !self.ready || !(withheld || self.goals.goes_on()) {
            return stopped;
        }
        // Between two of the goal's turns there is none to interrupt, and
        // the goal is all there is to stop.
        let between = self.turn().is_none() && !self.starting_turn();
        let mut step = match stopped {
            Err(_) if between => Step::default(),
            stopped => stopped?,
        };
        if !self.goals.goes_on() {
            return Ok(step);
        }
        let turn = step
            .writes
            .iter()
            .find(|frame| frame["method"] == "turn/interrupt")
            .and_then(|frame| frame["params"]["turnId"].as_str())
            .map(str::to_owned);
        if between {
            self.stop_queue();
        }
        self.idle_retirement.refresh_goal();
        let mut pause = Step::default();
        let paused = self.call(
            &mut pause,
            "thread/goal/set",
            json!({"threadId":self.thread,"status":"paused","origin":origin}),
            Pending::GoalStop {
                turn,
                next_turn: if self.held_stop == HeldStop::Waiting {
                    NextTurn::Held
                } else {
                    NextTurn::End
                },
                until: Some(Instant::now() + STOP_WAIT),
            },
        );
        match paused {
            Ok(()) => {
                // Codex takes them in order, so the interrupted turn finds
                // the goal paused.
                pause.writes.append(&mut step.writes);
                step.writes = pause.writes;
            }
            Err(message) if between => return Err(message),
            // The interrupt still goes.
            Err(message) => step.events.push(not_paused(&message)),
        }
        Ok(step)
    }

    /// Codex's answer to a stop's pause. The row comes with its notification.
    pub(super) fn goal_stop_answered(
        &mut self,
        interrupted: Option<&str>,
        next_turn: NextTurn,
        frame: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        match frame.get("error") {
            // The goal can have begun another turn before cagents heard of it.
            // It is the same stop, so a message queued since still goes after
            // it.
            None => {
                if next_turn == NextTurn::End
                    && self.turn().is_none_or(|turn| Some(turn) == interrupted)
                {
                    self.goals.stopped_at = Some(Instant::now());
                }
                self.end_next_turn(interrupted, next_turn, step)?;
            }
            // It ended before the stop reached it, so nothing goes on.
            Some(error) if has_no_goal(error) => {}
            Some(_) if next_turn == NextTurn::Wanted => {}
            Some(error) => step.events.push(not_paused(reason(error))),
        }
        self.goal_stop_settled(interrupted, step);
        Ok(())
    }

    /// Ends a turn the goal began after the one a stop interrupted. One that a
    /// message or `/compact` began is the reader's, and goes on.
    fn end_next_turn(
        &mut self,
        interrupted: Option<&str>,
        next_turn: NextTurn,
        step: &mut Step,
    ) -> Result<(), String> {
        let Some(turn) = self.turn().filter(|turn| Some(*turn) != interrupted) else {
            return Ok(());
        };
        if next_turn == NextTurn::End && !self.compacts(turn) {
            self.goals.unwanted = Some(turn.to_owned());
        }
        self.end_unwanted_turn(step)
    }

    /// Whether `turn` is the one a `/compact` began.
    fn compacts(&self, turn: &str) -> bool {
        self.tracked_compaction
            .as_ref()
            .is_some_and(|compaction| compaction.turn.as_deref() == Some(turn))
    }

    /// `turn` began, and no message sent from here is known to have begun it.
    pub(super) fn turn_began_by_itself(&mut self, turn: &str) {
        self.goals.turn_began();
        let stopped = self.goals.may_have_begun();
        self.goals.stopped_at = None;
        if stopped && !self.compacts(turn) {
            self.goals.unwanted = Some(turn.to_owned());
        } else if !self.stop_unconfirmed() {
            // No stop is meant for this turn, so none says anything of what is
            // queued during it.
            self.stopped = None;
        }
    }

    /// Whether the turn under way is one a stop may still end.
    pub(super) fn unwanted_turn_runs(&self) -> bool {
        self.goals.unwanted.is_some() && self.goals.unwanted.as_deref() == self.turn()
    }

    /// Interrupts the turn a stop may still end, once it is known whose it is.
    pub(super) fn end_unwanted_turn(&mut self, step: &mut Step) -> Result<(), String> {
        if !self.unwanted_turn_runs() || self.goals.latest_turn == Began::Unknown {
            return Ok(());
        }
        let turn = self.goals.unwanted.take();
        if self.goals.latest_turn == Began::Itself
            && let Some(turn) = turn
        {
            // Closing the chat may have interrupted it already.
            if self.interrupted_turn.as_ref() != Some(&turn) {
                self.send_interrupt(turn.clone(), step)?;
                self.interrupted = InterruptedTurn::Named(turn);
            }
        } else if !self.stop_unconfirmed() {
            // A message began it, and Codex goes on to its queue after it,
            // unless it has been stopped too.
            self.stopped = None;
        }
        Ok(())
    }

    /// When the first stop still without an answer is given up. One whose own
    /// turn runs isn't: what is sent waits for that turn anyway.
    pub(super) fn goal_stop_deadline(&self) -> Option<Instant> {
        self.pending
            .values()
            .filter_map(|pending| match pending {
                Pending::GoalStop { turn, until, .. }
                    if turn.is_none() || turn.as_deref() != self.turn() =>
                {
                    *until
                }
                _ => None,
            })
            .min()
    }

    /// Gives up a stop whose pause Codex left unanswered, or nothing could be
    /// sent again.
    pub(super) fn give_up_goal_stop(&mut self, now: Instant) -> Option<Step> {
        let due = self.goal_stop_deadline().filter(|until| *until <= now)?;
        let (interrupted, next_turn) =
            self.pending
                .values_mut()
                .find_map(|pending| match pending {
                    Pending::GoalStop {
                        turn,
                        next_turn,
                        until,
                    } if *until == Some(due) => {
                        *until = None;
                        Some((turn.clone(), *next_turn))
                    }
                    _ => None,
                })?;
        let mut step = Step::default();
        // A later stop still waits for its own answer.
        if self.stop_unconfirmed() {
            return Some(step);
        }
        if let Err(error) = self.end_next_turn(interrupted.as_deref(), next_turn, &mut step) {
            tracing::debug!(%error, "Could not interrupt the goal's next turn");
        }
        if next_turn != NextTurn::Wanted {
            step.events.push(Event::Error {
                message: STOP_UNANSWERED.into(),
                fatal: false,
            });
        }
        self.goal_stop_settled(interrupted.as_deref(), &mut step);
        Some(step)
    }

    /// Lets what was queued since a stop go, now that nothing it could still
    /// end is awaited.
    fn goal_stop_settled(&mut self, interrupted: Option<&str>, step: &mut Step) {
        if !self.activity.is_busy() {
            self.read_stopped_queue(step);
            if interrupted.is_some()
                && !self.goals.may_have_begun()
                && let Some(stopped) = &self.stopped
                && stopped.written.is_empty()
            {
                // The turn ended before the stop reached it, and Codex goes on
                // to its queue.
                self.stopped = None;
            }
        }
    }
}

#[cfg(test)]
mod tests;
