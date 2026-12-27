//! `/goal` as Codex's app-server runs it: typed calls on the thread, not text
//! for the model. The rows it writes are the ones other providers' goals get.

use super::confirmed::{Restore, resume_refused};
use super::paused_goal::PausedGoals;
use super::*;
use std::time::{Duration, Instant};

/// Codex refuses a longer objective.
const MAX_OBJECTIVE: usize = 4_000;
/// How long an idle Codex is given to begin its goal's next turn, which takes it
/// a moment. One that can't leaves the goal active and says nothing.
const NEXT_TURN_WAIT: Duration = Duration::from_secs(5);
/// How long a stop's pause may go unanswered, and what is asked of a goal before
/// its thread is resumed. Codex takes milliseconds.
const STOP_WAIT: Duration = Duration::from_secs(10);
const STOP_UNANSWERED: &str = "Codex hasn't confirmed that the goal is paused, so it may start working again. Press Stop again if it does.";
const GOAL_WAITS: &str = "The goal goes on once this chat has its permission mode.";
const NOT_RESTED: &str =
    "Codex didn't pause the goal while its permission mode changes, so the goal keeps working.";
/// How long a pause that Codex took too long over still counts as the one asked
/// for here. One that comes later is someone else's.
const LATE_PAUSE: std::time::Duration = std::time::Duration::from_secs(60);
const MODE_NOT_TAKEN: &str = "Codex didn't take the new permission mode, so the goal is paused.";
const LEFT_UNREAD: &str = "Codex didn't say whether this chat has a goal";
const LEFT_NOT_PAUSED: &str = "Codex didn't answer when asked to pause this chat's goal";
const NO_GOAL: &str = "No goal is set. Send /goal followed by what to finish.";

pub(super) fn listed() -> chat::SlashCommand {
    chat::SlashCommand {
        name: chat::GOAL_COMMAND.into(),
        description: "Give Codex a goal to keep working on; also pause, resume, clear".into(),
    }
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

    /// Whether Codex works on the goal no longer after it.
    fn ends(&self) -> bool {
        matches!(self, Self::Clear | Self::Status("paused"))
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
    /// The goal the last server left active, paused here until the thread was
    /// checked and has its mode, and Codex reports it active again.
    resting: Option<Value>,
    /// Which goals were paused so and have yet to go on, for the next opening
    /// should this chat close first.
    pub(super) own_pauses: PausedGoals,
    /// Whose stop, as a pause's origin, came while the chat opened and no goal
    /// rested here yet. It is applied once Codex has told of the goal, unless
    /// the person had Codex work again before that.
    early_stop: Option<&'static str>,
    /// Codex didn't tell whether the last server left one.
    pub(super) unread: bool,
    /// The goal the last process paused while the permission mode changed, as
    /// its [`Event::LeftToDo`] named it.
    paused_here: Option<Value>,
    /// The goal as Codex last reported it.
    reported: Option<Value>,
    /// The pause of a goal that rests while the permission mode changes.
    rest: Option<Rest>,
    /// The goal whose pause Codex took too long over, as it is once Codex pauses
    /// it after all, and since when. The person was told that it keeps working.
    pub(super) late_pause: Option<(Value, Instant)>,
    /// The person paused, cleared or stopped the goal, and Codex has yet to
    /// report it.
    ending: bool,
    /// When Codex last said that the goal goes on no longer.
    rested_at: Option<Instant>,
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
    /// The goal the chat had on the account it moved from, until Codex says
    /// whether it has one here.
    left: Option<String>,
}

#[derive(Default)]
struct Rest {
    /// Codex has paused the goal.
    paused: bool,
    /// And reported it, so that one reported active since was set going by
    /// someone else.
    reported: bool,
}

/// What tells a goal from any other.
pub(super) fn identity(goal: &Value) -> Value {
    json!({"createdAt":goal["createdAt"],"objective":goal["objective"]})
}

impl Goals {
    /// A thread just started has no goal, and Codex sends no snapshot for it.
    pub(super) fn fresh(&mut self) {
        *self = Self {
            heard: true,
            ..Self::default()
        };
    }

    /// The goal is one the last process paused for the permission mode, so it
    /// goes on once the thread has that.
    pub(super) fn take_over(&mut self, goal: Value) {
        self.paused_here = Some(goal);
    }

    pub(super) fn was_paused_here(&self) -> bool {
        self.paused_here.is_some()
    }

    /// What tells the goal that rests here from any other.
    pub(super) fn left_resting(&self) -> Option<Value> {
        self.resting.as_ref().map(identity)
    }

    /// The goal Codex works on, also while it rests here.
    pub(super) fn under_way(&self) -> Option<&Value> {
        let active = self.reported.as_ref().filter(|_| self.is("active"));
        active.or(self.resting.as_ref())
    }

    pub(super) fn forget_resting(&mut self) {
        self.resting = None;
    }

    /// What the person starts now is no longer what that stop was for.
    pub(super) fn forget_early_stop(&mut self) {
        self.early_stop = None;
    }

    /// `message`, which ends the resume, with what became of a goal that rests.
    pub(super) fn with_resting(&mut self, message: String) -> String {
        if self.resting.take().is_some() {
            format!("{message} Its goal is paused, and goes on once this chat opens again.")
        } else {
            message
        }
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

    /// For a stop: a goal that rests while the mode changes stays paused, and
    /// is given to be told. `None` where Codex has yet to pause it.
    fn stay_paused(&mut self) -> Option<Value> {
        if self.starting || self.rest.as_ref().is_some_and(|rest| !rest.paused) {
            return None;
        }
        let goal = self.resting.take()?;
        self.rest = None;
        Some(goal)
    }

    /// Whether a turn that the goal began before a stop can still be announced.
    pub(super) fn may_have_begun(&self) -> bool {
        self.stopped_at.is_some_and(|at| at.elapsed() < STOP_WAIT)
    }
    /// Whether Codex would start another turn for the goal by itself.
    fn goes_on(&self) -> bool {
        self.is("active") && !self.rests() || self.starting
    }

    /// Whether the goal is paused while the permission mode changes.
    fn rests(&self) -> bool {
        self.rest.as_ref().is_some_and(|rest| rest.paused)
    }

    /// Whether a goal waits here to be set going again.
    pub(super) fn waits(&self) -> bool {
        self.resting.is_some()
    }

    /// Whether Codex ended the goal so lately that a turn it had begun for it
    /// can still show.
    pub(super) fn just_rested(&self) -> bool {
        self.rested_at
            .is_some_and(|at| at.elapsed() < super::mode_in_force::QUIET)
    }

    /// Whether the person ended the goal and Codex has yet to report it.
    pub(super) fn ends(&self) -> bool {
        self.ending
    }

    /// A `/goal` from here decides what becomes of a goal that rests.
    fn end_rest(&mut self) {
        if self.rest.take().is_some_and(|rest| rest.paused)
            && let Some(goal) = &mut self.current
            && goal.status == "active"
        {
            goal.status = "paused".into();
        }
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
        self.ending = false;
        let went_on = before.as_ref().is_some_and(|goal| goal.status == "active");
        if went_on && !self.is("active") {
            self.rested_at = Some(Instant::now());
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
            // Often it was paused as an earlier process ended.
            _ if opening && goal.status == "paused" => {
                format!("{}. Send /goal resume to go on with it.", told(goal))
            }
            Some(before) if before.objective == goal.objective => changed(&goal.status).into(),
            _ => told(goal),
        })
    }

    pub(super) fn unfinished(&self) -> Option<&str> {
        self.current
            .as_ref()
            .filter(|goal| goal.status != "complete")
            .map(|goal| goal.objective.as_str())
    }

    /// The chat had `goal` on the account it moved from. Returns the row that
    /// says it isn't here, once Codex has said so.
    pub(super) fn stayed_behind(&mut self, goal: String) -> Option<Event> {
        if !self.heard {
            self.left = Some(goal);
            return None;
        }
        self.unfinished().is_none().then(|| stayed_behind(&goal))
    }
}

/// Whether two reports tell of the same goal.
fn is_same(one: &Value, other: &Value) -> bool {
    ["createdAt", "objective"]
        .iter()
        .all(|key| one[key] == other[key])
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

/// Its ID is fixed, so a move asked for twice says it once.
fn stayed_behind(goal: &str) -> Event {
    let mut event = session_notice(format!(
        "The goal stayed with the account this chat was on before. \
         Send it again after /goal to set it here: {goal}"
    ));
    if let Event::Item(item) = &mut event {
        item.id = "codex-goal:stayed-behind".into();
    }
    event
}

fn changed(status: &str) -> &'static str {
    match status {
        "active" => "Goal resumed.",
        "paused" => "Goal paused. Send /goal resume to carry on.",
        "blocked" => {
            "Goal blocked: Codex can't get further by itself. Send /goal resume to try again."
        }
        "usageLimited" => {
            "Goal stopped by a usage limit. Once this account has usage again, send /goal resume if the goal hasn't gone on. After moving to another account, send the whole goal again."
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

/// Whether `error` says that a thread has no goal that could go on: none, or a
/// Codex without goals.
pub(super) fn leaves_none(error: &Value) -> bool {
    error["code"] == -32601
        || has_no_goal(error)
        || reason(error).contains("goals feature is disabled")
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

    /// Whether the person ended the goal, by a stop or a `/goal`, and Codex
    /// never answered, also where the stop was given up since. One they set
    /// going again after the stop isn't ended.
    pub(super) fn goal_stop_unanswered(&self) -> bool {
        self.pending.values().any(|pending| match pending {
            Pending::GoalStop { next_turn, .. } => *next_turn != NextTurn::Wanted,
            Pending::Goal(request) => request.call.ends(),
            _ => false,
        })
    }

    /// Whether Codex has, or was just asked for, a goal it works on by itself.
    /// One `kept_back` here hasn't reached it.
    pub(super) fn goal_goes_on(&self, kept_back: bool) -> bool {
        self.goals.is("active") && !self.goals.rests()
            || (!kept_back && (self.goals.starting || self.goal_unanswered()))
    }

    /// Pauses a goal under way before the permission mode changes to a narrower
    /// one, so that none of its turns begins in the mode before. True while
    /// Codex has yet to say what becomes of the goal. One that Codex won't
    /// pause goes on.
    pub(super) fn rest_goal(&mut self, rested: &mut bool, step: &mut Step) -> Result<bool, String> {
        if self.goal_unanswered() || self.goals.starting || self.goals.ending {
            return Ok(true);
        }
        if *rested {
            return Ok(self.goals.rest.is_some());
        }
        let Some(mut goal) = self.goals.reported.clone() else {
            return Ok(false);
        };
        self.call(
            step,
            "thread/goal/set",
            json!({"threadId":self.thread,"status":"paused","origin":"automatic"}),
            Pending::GoalRest,
        )?;
        *rested = true;
        self.idle_retirement.refresh_goal();
        goal["status"] = json!("paused");
        self.goals.resting = Some(goal);
        self.goals.rest = Some(Rest::default());
        self.goals.late_pause = None;
        Ok(true)
    }

    /// Codex's answer to that pause.
    pub(super) fn goal_rest_answered(&mut self, frame: &Value, step: &mut Step) {
        // Without one, a stop or a `/goal` has come since and tells its own.
        if self.goals.rest.is_none() {
            if frame["result"]["goal"]["status"] == "paused" {
                self.goal_paused_late(step);
            } else {
                self.goals.late_pause = None;
            }
            return;
        }
        match frame.get("error") {
            Some(error) if leaves_none(error) => {
                self.goals.rest = None;
                self.goals.resting = None;
            }
            None if frame["result"]["goal"]["status"] == "paused" => {
                self.goal_rests(step);
            }
            _ => self.goal_never_rested(step),
        }
    }

    fn goal_rests(&mut self, step: &mut Step) {
        let Some(rest) = &mut self.goals.rest else {
            return;
        };
        let paused = std::mem::replace(&mut rest.paused, true);
        self.goals.rested_at = Some(Instant::now());
        if !paused {
            self.goal_waits(step);
        }
    }

    /// Codex didn't pause the goal, which goes on.
    pub(super) fn goal_never_rested(&mut self, step: &mut Step) {
        if self.goals.rest.as_ref().is_some_and(|rest| !rest.paused) {
            self.goals.rest = None;
            let unanswered = self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::GoalRest));
            self.goals.late_pause = self
                .goals
                .resting
                .take()
                .filter(|_| unanswered)
                .map(|goal| (goal, Instant::now()));
            step.events.push(session_notice(NOT_RESTED.into()));
        }
    }

    /// Codex paused the goal after all. It rests for the mode as if that had
    /// come in time, and goes on where the mode is there.
    fn goal_paused_late(&mut self, step: &mut Step) {
        let Some((goal, _)) = self
            .goals
            .late_pause
            .take()
            .filter(|(_, since)| since.elapsed() < LATE_PAUSE)
        else {
            return;
        };
        self.goals.resting = Some(goal);
        self.goals.rest = Some(Rest {
            paused: true,
            reported: false,
        });
        self.goals.rested_at = Some(Instant::now());
        if !self.ready {
            // The chat tells of it once it has opened.
        } else if self.has_awaited_mode() || self.mode_pending() {
            self.goal_waits(step);
        } else {
            self.goal_rests_on(step);
        }
    }

    /// The mode the goal rested for doesn't come, so it stays paused.
    pub(super) fn goal_rests_on(&mut self, step: &mut Step) {
        if let Some(rest) = self.goals.rest.take()
            && let Some(rested) = self.goals.resting.take()
            && rest.paused
        {
            self.forget_own_pause();
            // The row below says more than the one for any pause.
            let _ = self.goals.observe(goal(&rested));
            self.goals.reported = Some(rested);
            self.tell_goal_without_mode(step);
        }
    }

    fn tell_goal_without_mode(&self, step: &mut Step) {
        let way_on = if self.unconfirmed.is_some() || self.confirmed_policy.on_the_way() {
            "Choose a permission mode, then send /goal resume to go on with it."
        } else {
            "Send /goal resume to go on with it in the mode this chat has."
        };
        step.events
            .push(session_notice(format!("{MODE_NOT_TAKEN} {way_on}")));
    }

    /// Codex didn't take the mode that [`Self::go_on_with_goal`] waited for, so
    /// neither the goal nor its text begins a turn in the one before. `held`
    /// says whether the goal was kept back. One that waits for its model goes
    /// out only after that.
    pub(super) fn goal_stays_stopped(&mut self, held: bool, step: &mut Step) {
        let unsent = self.pending.values().any(|pending| {
            matches!(pending, Pending::Goal(request)
                if request.instead.is_some() && (held || request.model_first))
        });
        if unsent && self.withhold_text_for_goal() {
            self.tell_goal_without_mode(step);
        }
    }

    /// Whether Codex has more turns of a goal to start, those of one that
    /// waits for its model or for the permission mode included.
    pub(super) fn goal_has_turns_to_come(&self) -> bool {
        self.goals.goes_on()
            || self.goals.waits()
            || self.pending.values().any(|pending| {
                matches!(pending, Pending::Goal(request) if request.model_first && !request.stopped)
            })
    }

    /// The thread settings that carry the chosen model, and nothing else.
    fn chosen_settings(&self) -> Value {
        let effort = self
            .selected
            .as_deref()
            .and_then(|model| self.chosen_reasoning(model));
        json!({"threadId":self.thread,"model":self.selected,"effort":effort})
    }

    /// Gives a goal's next turns the chosen model. Codex starts them itself,
    /// with the thread's settings, so they never see the choice that waits for
    /// the next `turn/start`. That one stays for the reader's own next turn.
    pub(super) fn change_goal_model(&mut self, step: &mut Step) {
        let settings = self.chosen_settings();
        match self.call(step, "thread/settings/update", settings, Pending::GoalModel) {
            Ok(()) => step.events.push(self.status_event(
                self.activity.is_busy(),
                "Model/reasoning selection will apply from the goal's next turn".into(),
            )),
            Err(message) => self.goal_keeps_model(&message, step),
        }
    }

    /// Codex's answer to that. Its notification says what the thread now has.
    pub(super) fn goal_model_answered(&self, frame: &Value, step: &mut Step) {
        let Some(error) = frame.get("error") else {
            return;
        };
        // A later choice has yet to be answered, and that one counts.
        if !self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::GoalModel))
        {
            self.goal_keeps_model(reason(error), step);
        }
    }

    fn goal_keeps_model(&self, reason: &str, step: &mut Step) {
        step.events.push(self.choice_waits());
        // A goal that is over or paused has no turns to warn of.
        if self.goal_has_turns_to_come() {
            step.events.push(Event::Error {
                message: format!(
                    "The goal's next turns keep the earlier model and effort. Your choice waits for the next turn you start. Codex didn't take it for the goal: {reason}"
                ),
                fatal: false,
            });
        }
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
        let arguments = chat::goal_arguments(typed).ok_or("Not a /goal command")?;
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
        if !matches!(call, Call::Get) {
            self.goals.end_rest();
        }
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
            self.goals.ending = false;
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
            ("thread/settings/update", self.chosen_settings())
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
        // What Codex reports from here on is the person's doing.
        if !matches!(request.call, Call::Get) {
            self.goals.resting = None;
            self.goals.late_pause = None;
            self.goals.ending = request.call.ends();
            self.forget_own_pause();
        }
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
            self.goals.ending = false;
            step.events.push(Event::Error {
                message: message.clone(),
                fatal: false,
            });
        } else {
            let answer = &frame["result"];
            let now = goal(&answer["goal"]);
            let note = match &request.call {
                Call::Get => Some(match &now {
                    Some(goal) if self.goals.resting.is_some() && goal.status == "paused" => {
                        format!("{}. {GOAL_WAITS}", told(goal))
                    }
                    Some(goal) => told(goal),
                    None => NO_GOAL.to_owned(),
                }),
                Call::Clear => (answer["cleared"] != true).then(|| NO_GOAL.to_owned()),
                Call::Set(_) | Call::Status(_) if now == request.before => {
                    self.goals.asked = None;
                    self.goals.starting = false;
                    self.goals.ending = false;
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
        self.goals.reported = value.is_object().then(|| value.clone());
        match &self.goals.late_pause {
            Some((late, _)) if is_same(value, late) && value["status"] == "paused" => {
                self.goal_paused_late(step);
            }
            Some((late, _)) if is_same(value, late) && value["status"] == "active" => {}
            // It is another, or has finished or stopped by itself since, which
            // a pause that still comes doesn't undo.
            _ => self.goals.late_pause = None,
        }
        if let Some(resting) = &self.goals.resting {
            // Its pause is only cagents' own, and a usage update can still
            // have the status before it. Another goal is someone else's doing.
            let same = is_same(value, resting);
            let status = &value["status"];
            let resumed = *status == "active"
                && (self.goals.starting
                    || self.goals.rest.as_ref().is_some_and(|rest| rest.reported));
            if same && (*status == "paused" || (*status == "active" && !resumed)) {
                if *status == "paused" {
                    self.goal_rests(step);
                    if let Some(rest) = &mut self.goals.rest {
                        rest.reported = true;
                    }
                }
                return;
            }
            self.goals.resting = None;
            self.goals.rest = None;
            if resumed {
                // It can look as it did before it rested, which tells nothing.
                self.goals.starting = false;
            }
            self.forget_own_pause();
        }
        let opening = !self.goals.heard;
        let text = self.goals.observe(goal(value));
        let left = self.goals.left.take();
        let Some(text) = text else {
            if self.goals.unfinished().is_none() {
                step.events.extend(left.as_deref().map(stayed_behind));
            }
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

    /// Reads the goal the last server left, before the thread resumes.
    pub(super) fn read_left_goal(&mut self, step: &mut Step) -> Result<(), String> {
        self.goals.unread = false;
        self.call(
            step,
            "thread/goal/get",
            json!({"threadId":self.thread}),
            Pending::LeftGoal {
                until: Instant::now() + STOP_WAIT,
            },
        )
    }

    /// Goes on opening the thread, whose goal was `unread` or which has none.
    pub(super) fn attach_without_goal(
        &mut self,
        unread: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        self.goals.forget_resting();
        self.goals.unread = unread;
        self.attach_thread(step)
    }

    /// Until when Codex may leave unanswered what it was asked of the goal
    /// before the thread is resumed.
    pub(super) fn left_goal_deadline(&self) -> Option<Instant> {
        self.pending.values().find_map(|pending| match pending {
            Pending::LeftGoal { until } | Pending::LeftGoalPause { until } => Some(*until),
            _ => None,
        })
    }

    /// Goes on, or ends the opening, as if Codex had refused what it left
    /// unanswered for too long. An answer that still comes opens nothing.
    pub(super) fn give_up_left_goal(&mut self, now: Instant) -> Option<Step> {
        self.left_goal_deadline().filter(|until| *until <= now)?;
        let pending = self.pending.values_mut().find(|pending| {
            matches!(
                pending,
                Pending::LeftGoal { .. } | Pending::LeftGoalPause { .. }
            )
        })?;
        let read = matches!(pending, Pending::LeftGoal { .. });
        *pending = if read {
            Pending::ReportedMode
        } else {
            Pending::GoalRest
        };
        let mut step = Step::default();
        let resting = self.goals.resting.clone();
        let (goes_on, reason) = if !read {
            (self.goes_on_unpaused(&mut step), LEFT_NOT_PAUSED)
        } else if self.restore.is_none() {
            let attached = self.attach_without_goal(true, &mut step);
            (attached.map(|()| true), LEFT_UNREAD)
        } else {
            (Ok(false), LEFT_UNREAD)
        };
        if !read && goes_on == Ok(true) {
            // Codex can still come to that pause, which nobody chose.
            self.goals.late_pause = resting.map(|goal| (goal, now));
        }
        let failed = match goes_on {
            Ok(true) => None,
            Ok(false) => Some(self.goal_not_paused(reason)),
            Err(message) => Some(message),
        };
        step.events.extend(failed.map(|message| Event::Error {
            message,
            fatal: true,
        }));
        Some(step)
    }

    pub(super) fn left_goal_read(&mut self, result: &Value, step: &mut Step) -> Result<(), String> {
        let left = &result["goal"];
        let stopped = self.restore.as_ref().is_some_and(Restore::goal_stopped);
        let paused_here = self
            .goals
            .paused_here
            .take()
            .is_some_and(|goal| is_same(left, &goal));
        if left["status"] != "active" {
            if stopped {
                return self.attach_thread(step);
            }
            if paused_here && left["status"] == "paused" {
                self.goals.resting = Some(left.clone());
                self.goals.rest = Some(Rest {
                    paused: true,
                    reported: true,
                });
            } else if let Some(thread) = &self.thread
                && self.goals.own_pauses.is_ours(thread, left)
            {
                // One whose chat closed before it could go on again still rests.
                self.goals.resting = Some(left.clone());
            }
            self.apply_early_stop(step);
            return self.attach_thread(step);
        }
        self.call(
            step,
            "thread/goal/set",
            json!({"threadId":self.thread,"status":"paused","origin":"automatic"}),
            Pending::LeftGoalPause {
                until: Instant::now() + STOP_WAIT,
            },
        )?;
        // One the person had stopped only gets the pause it was still owed.
        if !stopped {
            let mut goal = left.clone();
            goal["status"] = json!("paused");
            self.goals.resting = Some(goal);
        }
        Ok(())
    }

    pub(super) fn left_goal_paused(
        &mut self,
        result: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        if result["goal"]["status"] != "paused" {
            return if self.goes_on_unpaused(step)? {
                Ok(())
            } else {
                Err(self.goal_not_paused("Codex didn't pause this conversation's goal"))
            };
        }
        // A stop since then has made the pause the person's.
        if self.goals.resting.is_some()
            && let Some(thread) = &self.thread
        {
            self.goals.own_pauses.note(thread, &result["goal"]);
        }
        self.apply_early_stop(step);
        self.attach_thread(step)
    }

    /// Keeps the goal that now rests paused, where a stop came before Codex
    /// had told of it. False where there was no such stop, or none rests.
    fn apply_early_stop(&mut self, step: &mut Step) -> bool {
        let Some(origin) = self.goals.early_stop.take() else {
            return false;
        };
        self.keep_resting(origin, step)
    }

    /// As [`Self::apply_early_stop`], for a goal that Codex was never asked for
    /// or didn't pause in time: one that goes on is paused now. `reported` says
    /// that Codex has just told of it.
    pub(super) fn stop_goal_once_known(&mut self, reported: bool, step: &mut Step) {
        if !self.ready || !(reported || self.goals.heard || self.goals.waits()) {
            return;
        }
        let Some(origin) = self.goals.early_stop else {
            return;
        };
        if self.apply_early_stop(step) || !self.goals.goes_on() {
            return;
        }
        // The turn that the stop interrupted. Any that the goal began since
        // ends once Codex has paused it.
        let turn = match &self.interrupted {
            InterruptedTurn::Named(turn) => Some(turn.clone()),
            InterruptedTurn::None | InterruptedTurn::Ended => None,
        };
        if turn.is_none() && self.turn().is_none() && self.held_stop != HeldStop::Waiting {
            self.stop_queue();
        }
        if let Err(message) = self.pause_goal(turn, origin, step) {
            step.events.push(not_paused(&message));
        }
    }

    /// Leaves a goal that rests paused, for a stop. False where none does.
    fn keep_resting(&mut self, origin: &str, step: &mut Step) -> bool {
        let Some(goal) = self.goals.stay_paused() else {
            return false;
        };
        // A stop of the daemon's own leaves it to go on at the next opening.
        if origin == "user" {
            self.forget_own_pause();
        }
        self.goal_reported(&goal, step);
        true
    }

    /// Opens a chat whose goal Codex didn't pause, where the goal can go on at
    /// once. False where that has to wait for the chat's mode.
    pub(super) fn goes_on_unpaused(&mut self, step: &mut Step) -> Result<bool, String> {
        if self.restore.is_some() || !self.needs_no_pause() {
            return Ok(false);
        }
        self.goals.forget_resting();
        self.attach_thread(step)?;
        Ok(true)
    }

    /// The goal goes on again, or what becomes of it is someone else's doing.
    fn forget_own_pause(&self) {
        if let Some(thread) = &self.thread {
            self.goals.own_pauses.forget(thread);
        }
    }

    /// What a person is told when `reason` keeps the thread closed, since its
    /// goal would go on at once.
    pub(super) fn goal_not_paused(&self, reason: &str) -> String {
        if self.restore.is_some() {
            return resume_refused(reason);
        }
        format!(
            "{}. This chat's goal would go on before the chat has its permission mode, so the chat was closed again. Try again.",
            reason.trim_end().trim_end_matches('.')
        )
    }

    /// Whether the thread has its mode, and that is the one it was still to be
    /// given.
    pub(super) fn has_awaited_mode(&self) -> bool {
        self.unconfirmed.is_none()
            && self.awaited_mode.as_deref().is_none_or(|awaited| {
                let shown = self
                    .permission_mode
                    .as_deref()
                    .and_then(permission_settings);
                let within = || {
                    let settings = self.confirmed_policy.settings();
                    settings.is_some_and(|(approval, sandbox)| {
                        policy_within(approval, sandbox, awaited)
                    })
                };
                shown.is_some() && shown == permission_settings(awaited)
                    || self.awaited_is_most && within()
            })
    }

    /// Says that a goal rests on, where the thread is ready but for its mode.
    pub(super) fn goal_waits(&self, step: &mut Step) {
        if self.goals.resting.is_some() && !self.has_awaited_mode() {
            step.events.push(session_notice(GOAL_WAITS.into()));
        }
    }

    /// Sets the goal going again that rested while the thread resumed, once
    /// that has the mode it is to have.
    pub(super) fn set_goal_going(&mut self, step: &mut Step) {
        if !self.ready
            || self.goals.resting.is_none()
            || self.goals.starting
            || !self.has_awaited_mode()
            || self.goals.rest.as_ref().is_some_and(|rest| !rest.paused)
            || self.goals.rest.is_some() && (self.switch.is_some() || self.earlier_mode_pending())
        {
            return;
        }
        self.awaited_mode = None;
        self.goals.rest = None;
        self.idle_retirement.refresh_goal();
        match self.call(
            step,
            "thread/goal/set",
            json!({"threadId":self.thread,"status":"active","origin":"automatic"}),
            Pending::GoalOn,
        ) {
            Ok(()) => self.goals.starting = true,
            Err(message) => self.goal_stays_paused(&message, step),
        }
    }

    /// Codex's answer to that. The row comes with its notification.
    pub(super) fn goal_on_answered(&mut self, frame: &Value, step: &mut Step) {
        let Some(error) = frame.get("error") else {
            self.forget_own_pause();
            return;
        };
        self.goals.starting = false;
        if has_no_goal(error) {
            self.goals.resting = None;
            self.forget_own_pause();
        } else {
            self.goal_stays_paused(reason(error), step);
        }
    }

    fn goal_stays_paused(&mut self, reason: &str, step: &mut Step) {
        // Without one, a stop or a /goal has come since and tells its own.
        let Some(goal) = self.goals.resting.take() else {
            return;
        };
        self.goal_reported(&goal, step);
        step.events.push(Event::Error {
            message: format!("The goal couldn't be set going again. Codex said: {reason}"),
            fatal: false,
        });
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

    /// An interrupt that also pauses an active goal, or Codex would go on with
    /// it after the reader's next message. Closing the chat sends
    /// [`Command::Interrupt`] itself, and leaves the goal to go on when the
    /// chat reopens.
    pub(super) fn stop_with_goal(
        &mut self,
        stopped: Result<Step, String>,
        origin: &'static str,
    ) -> Result<Step, String> {
        let mut refused = Step::default();
        if !self.stop_held(&mut refused) {
            let mut step = self.stop_sent_goal(stopped, origin)?;
            self.tell_left_to_do(&mut step);
            return Ok(step);
        }
        // Without what was kept back there may have been nothing else to stop.
        let mut step = self.stop_sent_goal(stopped, origin).unwrap_or_default();
        step.writes.append(&mut refused.writes);
        step.events.append(&mut refused.events);
        step.prompt_acknowledgement = refused.prompt_acknowledgement;
        step.compaction = refused.compaction;
        self.tell_left_to_do(&mut step);
        Ok(step)
    }

    fn stop_sent_goal(
        &mut self,
        stopped: Result<Step, String>,
        origin: &'static str,
    ) -> Result<Step, String> {
        let mut kept = Step::default();
        // Until Codex has paused it, the goal may yet go on as the chat opens.
        let pausing = self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::LeftGoalPause { .. }));
        if !pausing && self.keep_resting(origin, &mut kept) {
            let mut step = stopped.unwrap_or_default();
            step.events.append(&mut kept.events);
            return Ok(step);
        }
        // The person's stop outlasts one of the daemon's.
        if !self.ready && stopped.is_ok() && self.goals.early_stop != Some("user") {
            self.goals.early_stop = Some(origin);
        }
        let withheld = self.withhold_goal();
        if !self.ready || !(withheld || self.goals.goes_on()) {
            return stopped;
        }
        // Between two of the goal's turns there is none to interrupt, and
        // the goal is all there is to stop.
        let between = self.turn().is_none() && self.held_stop != HeldStop::Waiting;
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
        match self.pause_goal(turn, origin, &mut step) {
            Ok(()) => {}
            Err(message) if between => return Err(message),
            // The interrupt still goes.
            Err(message) => step.events.push(not_paused(&message)),
        }
        Ok(step)
    }

    /// The reader cancelled an approval of `turn`, and Codex ends that turn as
    /// for a Stop. `step` holds their answer, which goes whatever becomes of
    /// the pause.
    pub(super) fn stopped_by_answer(&mut self, turn: Option<String>, step: &mut Step) {
        self.goals.keep_turn();
        self.stop_queue();
        self.withhold_text_for_goal();
        self.stop_held(step);
        if let Some(goal) = self.goals.stay_paused() {
            self.forget_own_pause();
            self.goal_reported(&goal, step);
            return;
        }
        self.withhold_goal();
        if self.goals.goes_on()
            && let Err(message) = self.pause_goal(turn, "user", step)
        {
            step.events.push(not_paused(&message));
        }
    }

    /// Has Codex pause the goal before it takes what `step` holds, which ends
    /// `turn`.
    fn pause_goal(
        &mut self,
        turn: Option<String>,
        origin: &'static str,
        step: &mut Step,
    ) -> Result<(), String> {
        self.idle_retirement.refresh_goal();
        let mut pause = Step::default();
        self.call(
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
        )?;
        self.goals.resting = None;
        self.goals.rest = None;
        self.goals.late_pause = None;
        self.goals.ending = true;
        self.forget_own_pause();
        // Codex takes them in order, so the turn that ends finds the goal
        // paused.
        pause.writes.append(&mut step.writes);
        step.writes = pause.writes;
        Ok(())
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
            Some(error) => {
                self.goals.ending = false;
                step.events.push(not_paused(reason(error)));
            }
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
            self.goals.ending = false;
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
