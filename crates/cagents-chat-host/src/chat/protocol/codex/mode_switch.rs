//! Changing a thread's permission mode where one update isn't enough.
//!
//! A person can define a permission profile that denies more than a mode's
//! sandbox tells. Codex keeps those denials from one narrower mode to the next,
//! but full access ends them, and a narrower mode alone doesn't bring them
//! back. So the profile is named first, and the mode follows once Codex reports
//! the profile. The two can't go in one update.
//!
//! In between the thread has the profile's mode, which nobody chose. It isn't
//! told, and nothing begins a turn in it: what would is kept back until Codex
//! has taken the mode, and refused if it doesn't take that. The chat then shows
//! no mode, and nothing new starts until the person or cagents gives it one.
//!
//! A turn under way ends in the mode it has, but Codex can begin the next one
//! by itself for a message in its queue. So while one runs or could begin, the
//! mode goes ahead of the profile, which is named once nothing does. Codex
//! tells of its queue only after the fact, so a message can still begin a turn
//! between the profile and the mode. That one runs in the profile's own mode,
//! with all the profile denies.
//!
//! A mode that only Codex's own record of the thread names is no one's choice.
//! Where Codex doesn't take that, what was kept back goes out all the same, in
//! no wider mode than the thread was opened in. So it does, and a goal with it,
//! where the mode Codex didn't take allows more than the one that stays.
//!
//! Where the profile can't be had, the mode is still set, and the person is
//! told that the profile isn't.
use super::adapter::STILL_STOPPING;
use super::{
    Adapter, Codex, Command, Event, MODE_REPORT_WAIT, Pending, PromptMode, Step, Value,
    beyond_limits, chat, json, mode_in_force::QUIET, mode_within, permission_mode,
    permission_settings, session_notice,
};
use crate::agent::Provider;
use crate::agent_execution::permission::allows_no_more;
use crate::chat::failure::MODE_SET;
use std::time::Instant;

/// The requests that begin a turn, or take the thread's settings elsewhere.
const BEGINS_WORK: [&str; 6] = [
    "turn/start",
    "thread/queue/add",
    "thread/queue/start",
    "thread/goal/set",
    "thread/compact/start",
    "thread/fork",
];

/// What follows [`MODE_SET`] where the profile isn't applied.
pub(super) const UNKNOWN_PROFILE: &str = "Codex didn't say whether this account has a permission profile of its own, so none is applied. Choose the mode again, or start a new chat if that doesn't help.";
const GOAL_GOES_ON: &str = "this account's own permission profile can't be applied while Codex works on a goal. Send /goal pause, choose the mode again, then send /goal resume.";
const PROFILE_WAITED: &str = "Codex didn't answer in time, so this account's own permission profile isn't applied. Choose the mode again.";
const UNANSWERED: &str = "Codex didn't answer in time. Choose the mode again.";
const NOT_SENT: &str = "The permission mode wasn't changed, so this wasn't sent.";
pub(super) const NO_MODE: &str = "Codex didn't take this chat's permission mode, so this wasn't sent. Choose a permission mode, then send it again.";
const ONE_AT_A_TIME: &str =
    "Codex is still changing this chat's permission mode. Send this again in a moment.";
const EARLIER_MODE: &str = "This turn began before your permission change, so your message wasn't added. Use “Send when it's done”, or stop the turn.";

/// A change of mode under way.
pub(super) struct Switch {
    /// The mode chosen last.
    mode: String,
    stage: Stage,
    /// When this stage has taken too long.
    until: Instant,
    /// The config was read for this change.
    config_read: bool,
    /// It waited for a stop, whose end of the goal Codex reports last.
    stopping: bool,
    /// It asked for a goal's pause.
    rested: bool,
    /// The mode Codex was given ahead of the profile.
    ahead: Option<String>,
    /// A turn began since the mode was chosen, before Codex was asked for it.
    turn_began: bool,
    /// A turn began in the mode that went ahead, without the profile, which the
    /// person is told once.
    begun_without: Begun,
    /// Since when no turn runs, while this waits.
    idle_from: Option<Instant>,
    /// That has lasted long enough for Codex's queue to have begun one.
    quiet: bool,
    /// The mode goes without the person's profile, and this tells them so once
    /// it is there.
    without: Option<String>,
    /// Requests kept back until the mode is there.
    held: Vec<Value>,
}

/// A mode the thread is to have that nobody is known to have chosen.
pub(super) struct Recorded {
    mode: String,
    /// The mode the thread was opened in, which it goes on in without that one.
    launch: Option<String>,
    /// Codex was asked for the launch's again, so what waits for that waits no
    /// longer than it takes.
    launch_asked: bool,
    /// Codex refused the mode or said nothing of it, and the chat went on
    /// without it.
    let_go: bool,
}

impl Recorded {
    pub(super) fn new(mode: String) -> Self {
        Self {
            mode,
            launch: None,
            launch_asked: false,
            let_go: false,
        }
    }

    fn is(&self, mode: &str) -> bool {
        self.mode == mode
    }

    /// Whether `mode`, which was just asked for, is the person's choice. Once
    /// this one was let go, whoever offered it was told that it isn't taken
    /// ([`Codex::let_recorded_go`]) and doesn't offer it again.
    pub(super) fn is_overtaken_by(&self, mode: &str) -> bool {
        self.let_go || !self.is(mode)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Begun {
    No,
    Yes,
    Told,
}

enum Stage {
    /// For an earlier choice to be reported and the config to be read.
    Waiting,
    /// For Codex to report this profile.
    Profile(String),
    /// For Codex to take this mode.
    Mode(String),
}

impl Switch {
    fn new(mode: String, stage: Stage) -> Self {
        Self {
            mode,
            stage,
            until: Instant::now() + MODE_REPORT_WAIT,
            config_read: false,
            stopping: false,
            rested: false,
            ahead: None,
            turn_began: false,
            begun_without: Begun::No,
            idle_from: None,
            quiet: false,
            without: None,
            held: Vec::new(),
        }
    }

    pub(super) fn mode(&self) -> &str {
        &self.mode
    }

    pub(super) fn a_turn_begins(&mut self) {
        self.turn_began = true;
        if self.went_ahead() && self.begun_without == Begun::No {
            self.begun_without = Begun::Yes;
        }
    }

    /// Whether a turn began since the mode was chosen that can't have it, as
    /// Codex wasn't asked for that yet.
    pub(super) fn turn_began(&self) -> bool {
        self.turn_began
            && match &self.stage {
                Stage::Waiting => !self.went_ahead(),
                Stage::Profile(_) => true,
                Stage::Mode(asked) => *asked != self.mode,
            }
    }

    /// Whether Codex was given the mode chosen last ahead of the profile.
    fn went_ahead(&self) -> bool {
        self.ahead.as_ref() == Some(&self.mode)
    }
}

/// Whether `mode` is full access, which ends what a profile denies.
pub(super) fn gives_full_access(mode: &str) -> bool {
    permission_settings(mode).is_some_and(|(_, sandbox)| sandbox == "dangerFullAccess")
}

/// Whether `mode` is known to allow more than `other`.
pub(super) fn allows_more(mode: &str, other: &str) -> bool {
    mode != other && allows_no_more(Provider::Codex, mode, other)
}

fn begins_work(frame: &Value) -> bool {
    frame["method"]
        .as_str()
        .is_some_and(|method| BEGINS_WORK.contains(&method))
        // Pausing a goal begins nothing.
        && frame["params"]["status"] != "paused"
}

fn joins_queue(frame: &Value) -> bool {
    frame["method"] == "thread/queue/add"
}

fn sets_goal(frame: &Value) -> bool {
    frame["method"] == "thread/goal/set"
}

/// What the person is told as Codex goes on with its queue in `mode` alone.
fn profile_follows(mode: &str, profile: &str) -> String {
    format!(
        "{} is set. This account's own permission profile “{profile}” applies again once Codex has finished its queue.",
        chat::permission_mode::label(Provider::Codex, mode)
    )
}

/// What the person is told where Codex says nothing of a mode nobody chose.
fn goes_on_without(mode: &str) -> String {
    format!(
        "Codex didn't confirm {}, which this chat had before, so it goes on in the permission mode it was opened in.",
        chat::permission_mode::label(Provider::Codex, mode)
    )
}

/// What the person is told where another mode was given up for `mode`, which
/// the thread had without the profile.
fn stays_without(mode: &str, why: &str) -> String {
    format!(
        "{} stays set, but {why}",
        chat::permission_mode::label(Provider::Codex, mode)
    )
}

fn not_put_back(profile: &str, reason: Option<&str>) -> String {
    let reason = reason
        .map(|reason| format!(" ({})", reason.trim_end().trim_end_matches('.')))
        .unwrap_or_default();
    format!(
        "this account's permission profile “{profile}” isn't applied{reason}. Check it in the account's Codex configuration, then choose the mode again."
    )
}

impl Codex {
    /// Whether one update changes the thread to `sandbox` and loses nothing.
    pub(super) fn switches_at_once(&self, sandbox: &str) -> bool {
        sandbox == "dangerFullAccess"
            || !self.confirmed_policy.left_profile()
            || self.confirmed_policy.profile_to_name() == Some(None)
    }

    /// Changes the thread to `mode`, by way of the person's own profile where
    /// the thread left it, and keeps back what begins a turn until it is there.
    pub(super) fn switch_mode(&mut self, mode: String, step: &mut Step) {
        if let Some((approval, sandbox)) = permission_settings(&mode) {
            self.confirmed_policy.ask(approval, sandbox);
        }
        self.idle_retirement.changed_settings = true;
        match &mut self.switch {
            // It goes in place of the one on its way.
            Some(switch) => {
                if switch.mode != mode {
                    if switch.ahead.is_some() {
                        switch.until = Instant::now() + MODE_REPORT_WAIT;
                    }
                    // What began in time for the one before is known by now.
                    switch.turn_began = switch.turn_began();
                    switch.mode = mode;
                }
            }
            None => self.switch = Some(Switch::new(mode, Stage::Waiting)),
        }
        self.go_on_switching(step);
    }

    /// Goes on once the thread is there: sets the `mode` it is to get, or what
    /// waited for the thread goes on, unless that is left without its mode.
    pub(super) fn go_on_with(&mut self, mode: Option<&str>, step: &mut Step) {
        match mode {
            Some(mode) => self.switch_mode(mode.to_owned(), step),
            None if self.unconfirmed.is_some() => self.end_switch(NO_MODE, step),
            None => self.go_on_switching(step),
        }
    }

    /// Names the profile that the last process left for this one, and then the
    /// mode the thread is to have, before anything begins here.
    pub(super) fn put_left_profile_back(&mut self) {
        // Until the thread's mode is confirmed, the person's choice puts it back.
        if !self.ready
            || self.unconfirmed.is_some()
            || !self.confirmed_policy.take_owed_profile()
            || !self.direct_input
        {
            return;
        }
        let has = self.reported_mode().map(str::to_owned);
        // Where that is only the most it may have, it stays with less.
        let awaited = self
            .awaited_mode
            .clone()
            .filter(|_| !self.awaited_is_most || !self.has_awaited_mode());
        let mode = awaited.or_else(|| has.clone());
        let Some(mode) = mode.filter(|mode| !gives_full_access(mode)) else {
            return;
        };
        let Some((approval, sandbox)) = permission_settings(&mode) else {
            return;
        };
        if self.switch.is_some() {
            return;
        }
        self.confirmed_policy.ask(approval, sandbox);
        self.idle_retirement.changed_settings = true;
        let mut switch = Switch::new(mode.clone(), Stage::Waiting);
        switch.ahead = has.filter(|has| *has == mode);
        self.switch = Some(switch);
    }

    /// Whether `mode` can be chosen while a turn runs, which goes on in the
    /// mode it has. One that allows more isn't, but the mode shown can be
    /// chosen again in place of one on its way.
    pub(super) fn changes_behind_turn(&self, mode: &str) -> bool {
        let shown = self.permission_mode.as_deref();
        self.turn_is_due()
            && !self.activity.is_compacting()
            && !self.compaction_pending()
            && shown.or(self.reported_mode()).is_some_and(|known| {
                !allows_no_more(Provider::Codex, mode, known)
                    || (known == mode && self.mode_pending())
            })
    }

    /// Whether a goal is kept back, so that Codex has yet to hear of it.
    pub(super) fn holds_a_goal(&self) -> bool {
        self.switch
            .as_ref()
            .is_some_and(|switch| switch.held.iter().any(sets_goal))
    }

    /// Whether a message that begins a turn is kept back.
    pub(super) fn holds_a_message(&self) -> bool {
        self.switch.as_ref().is_some_and(|switch| {
            let mut held = switch.held.iter();
            held.any(|frame| frame["method"] == "turn/start")
        })
    }

    /// Takes the next step that what Codex has said allows.
    pub(super) fn go_on_switching(&mut self, step: &mut Step) {
        if let Err(why) = self.next_of_switch(step) {
            self.give_up_switch(&why, step);
        }
    }

    /// Follows whether a turn runs, and lets go what only goes to Codex's queue
    /// behind the mode that went ahead.
    fn wait_behind_turns(&mut self, step: &mut Step) {
        let due = self.turn_is_due();
        let passes = self.queue_takes_more();
        let Some(switch) = &mut self.switch else {
            return;
        };
        if due {
            switch.idle_from = None;
            switch.quiet = false;
        } else if switch.idle_from.is_none() {
            switch.idle_from = Some(Instant::now());
            if switch.ahead.is_some() {
                switch.until = Instant::now() + MODE_REPORT_WAIT;
            }
        }
        if passes {
            let (queued, held): (Vec<_>, Vec<_>) = std::mem::take(&mut switch.held)
                .into_iter()
                .partition(joins_queue);
            switch.held = held;
            self.settle_begun(&queued);
            step.writes.extend(queued);
        }
    }

    /// Whether a turn runs and Codex has the mode for those that follow, so
    /// that what goes to its queue has that too.
    fn queue_takes_more(&self) -> bool {
        self.activity.turn_is_busy()
            && !self.mode_unanswered()
            && self
                .switch
                .as_ref()
                .is_some_and(|switch| matches!(switch.stage, Stage::Waiting) && switch.went_ahead())
    }

    fn next_of_switch(&mut self, step: &mut Step) -> Result<(), String> {
        // There is no thread yet to change.
        if self.unloaded {
            return Ok(());
        }
        self.wait_behind_turns(step);
        let Some(switch) = &self.switch else {
            return Ok(());
        };
        match &switch.stage {
            Stage::Profile(_) => return Ok(()),
            Stage::Mode(_) if self.mode_unanswered() => return Ok(()),
            // Codex takes requests in order, so what follows runs in the mode.
            Stage::Mode(taken) if *taken == switch.mode => {
                let busy = self.activity.turn_is_busy();
                // A stop can still reach the turn that this would begin.
                let stopping = self.stop_unconfirmed() && !switch.held.is_empty();
                // What goes to Codex's queue while a turn runs begins its own.
                let held = switch.held.iter().any(|frame| !busy || !joins_queue(frame));
                // One that runs in the mode before takes what is sent into
                // itself. With nothing to send, its end needn't be waited for,
                // unless the thread's settings aren't confirmed.
                let settling = if self.unconfirmed.is_some() {
                    busy || !self.mode_in_force()
                } else {
                    !self.mode_in_force() && (held || !busy)
                };
                self.tell_without_profile(step);
                if settling && let Some(switch) = &mut self.switch {
                    switch.until = Instant::now() + MODE_REPORT_WAIT;
                }
                if settling || stopping {
                    return Ok(());
                }
                self.show_confirmed(step);
                if let Some(switch) = self.switch.take() {
                    self.recorded.take_if(|recorded| recorded.is(&switch.mode));
                    for mut frame in switch.held {
                        // Kept back since before the thread was started.
                        if frame["params"]["threadId"].is_null() {
                            frame["params"]["threadId"] = json!(self.thread);
                        }
                        step.writes.push(frame);
                    }
                }
                // One that rested for the mode follows.
                self.set_goal_going(step);
                self.settle_begun(&step.writes);
                self.reserve_queued_turn();
                return Ok(());
            }
            Stage::Mode(_) => {}
            Stage::Waiting if switch.without.is_some() => {}
            Stage::Waiting => {
                // Only what the profile needs is to be read first.
                let at_once = permission_settings(&switch.mode)
                    .is_some_and(|(_, sandbox)| self.switches_at_once(sandbox));
                let reading = !at_once
                    && self
                        .pending
                        .values()
                        .any(|pending| matches!(pending, Pending::Config));
                let stopping = self.stop_unconfirmed();
                if reading || stopping || self.earlier_mode_pending() {
                    if let Some(switch) = &mut self.switch {
                        switch.stopping |= stopping;
                    }
                    return Ok(());
                }
            }
        }
        let mode = switch.mode.clone();
        let config_read = switch.config_read;
        let went_ahead = switch.went_ahead();
        let was_ahead = switch.ahead.is_some();
        let quiet = switch.quiet;
        let (approval, sandbox) =
            permission_settings(&mode).ok_or("Unsupported Codex permission mode")?;
        let at_once = switch.without.is_some() || self.switches_at_once(sandbox);
        // A goal's next turn could begin before the mode is there.
        let waits = switch.without.is_none()
            && !(at_once && self.widens_to(&mode))
            && (at_once || self.confirmed_policy.profile_to_name().is_some())
            && self.goal_goes_on(self.holds_a_goal());
        if waits {
            let mut rested = switch.rested;
            let asked = !rested;
            let waits = self.rest_goal(&mut rested, step)?;
            if rested && asked {
                self.awaited_mode = Some(mode.clone());
                self.awaited_is_most = false;
                self.switch_to(Stage::Waiting);
            }
            let ends = self.goals.ends();
            if let Some(switch) = &mut self.switch {
                switch.rested = rested;
                switch.stopping |= ends;
            }
            if waits {
                return Ok(());
            }
            if !at_once {
                return self.go_without_profile(GOAL_GOES_ON.into(), step);
            }
        }
        if at_once && went_ahead {
            // Codex has it already.
            self.switch_to(Stage::Mode(mode));
            return self.next_of_switch(step);
        }
        // Codex's queue begins its next turn some time after the last one.
        let waits = self.turn_is_due() || (self.queue_goes_on() && !quiet);
        let goes_ahead = waits && !went_ahead && (was_ahead || !self.widens_to(&mode));
        if at_once || goes_ahead {
            let beyond_limits = self.is_beyond_limits(approval, sandbox);
            self.call(
                step,
                "thread/settings/update",
                json!({
                    "threadId": self.thread,
                    "approvalPolicy": approval,
                    "sandboxPolicy": {"type": sandbox},
                }),
                Pending::PermissionMode {
                    mode: mode.clone(),
                    beyond_limits,
                },
            )?;
            self.settle_asked(&mode);
            self.confirmed_policy.sent(sandbox);
            if at_once {
                self.switch_to(Stage::Mode(mode));
                return Ok(());
            }
            self.switch_to(Stage::Waiting);
            if let Some(switch) = &mut self.switch {
                switch.ahead = Some(mode.clone());
            }
        }
        let Some(profile) = self.confirmed_policy.profile_to_name() else {
            if config_read {
                return self.go_without_profile(UNKNOWN_PROFILE.into(), step);
            }
            self.read_config(step)?;
            self.switch_to(Stage::Waiting);
            if let Some(switch) = &mut self.switch {
                switch.config_read = true;
            }
            return Ok(());
        };
        let profile = profile.unwrap_or_default().to_owned();
        if waits {
            if let Some(switch) = &mut self.switch
                && switch.begun_without == Begun::Yes
            {
                switch.begun_without = Begun::Told;
                step.events
                    .push(session_notice(profile_follows(&mode, &profile)));
            }
            return Ok(());
        }
        self.call(
            step,
            "thread/settings/update",
            json!({"threadId":self.thread,"approvalPolicy":approval,"permissions":profile}),
            Pending::Profile,
        )?;
        if let Some(switch) = &mut self.switch {
            switch.ahead = None;
        }
        self.switch_to(Stage::Profile(profile));
        Ok(())
    }

    /// Sends the mode by itself, since the profile can't be had. Codex takes
    /// requests in order, so it also ends what was asked for before.
    fn go_without_profile(&mut self, why: String, step: &mut Step) -> Result<(), String> {
        self.switch_to(Stage::Waiting);
        if let Some(switch) = &mut self.switch {
            switch.without = Some(why);
        }
        self.next_of_switch(step)
    }

    /// Codex took the mode that went without the profile. One given again
    /// before Codex reports it isn't told of twice.
    fn tell_without_profile(&mut self, step: &mut Step) {
        let Some(switch) = &mut self.switch else {
            return;
        };
        let Some(why) = switch.without.take() else {
            return;
        };
        let mode = switch.mode.clone();
        if self.first_lacks_profile(&mode) {
            step.events.push(Event::Error {
                message: format!("{MODE_SET} {why}"),
                fatal: false,
            });
        }
    }

    /// Whether the thread has `mode` without the profile and the person wasn't
    /// told yet, which they are now. Codex can have taken the profile after
    /// all, or the config can have said that there is none.
    fn first_lacks_profile(&mut self, mode: &str) -> bool {
        permission_settings(mode).is_some_and(|(_, sandbox)| !self.switches_at_once(sandbox))
            && self.confirmed_policy.first_told_without(mode)
    }

    /// The change that is given up had looked for the profile in vain, and the
    /// thread stays in `mode` without it. A row says so, since the chat's error
    /// is about the change.
    fn tell_stays_without(&mut self, mode: &str, step: &mut Step) {
        let without = self
            .switch
            .as_mut()
            .and_then(|switch| switch.without.take());
        if let Some(why) = without
            && self.first_lacks_profile(mode)
        {
            step.events.push(session_notice(stays_without(mode, &why)));
        }
    }

    fn switch_to(&mut self, stage: Stage) {
        if let Some(switch) = &mut self.switch {
            switch.stage = stage;
            switch.until = Instant::now() + MODE_REPORT_WAIT;
        }
    }

    /// Takes a report of the thread's settings, which `confirmed_policy` has.
    /// False when it tells of the profile on the way to the mode, whose own
    /// mode isn't the person's choice.
    pub(super) fn switch_reported(&mut self, settings: &Value, step: &mut Step) -> bool {
        let Some(switch) = &self.switch else {
            return true;
        };
        let reported = &settings["activePermissionProfile"]["id"];
        if let Stage::Profile(profile) = &switch.stage {
            if *reported == profile.as_str() {
                self.confirmed_policy.passes_by();
                // It took this after whatever it was asked for before.
                self.mode_unreported = None;
                self.switch_to(Stage::Waiting);
                return false;
            }
            // It changed the thread, but not to the profile.
            if settings.get("sandboxPolicy").is_some()
                && settings["sandboxPolicy"]["type"] != "dangerFullAccess"
                && permission_mode(&settings["approvalPolicy"], &settings["sandboxPolicy"])
                    .as_deref()
                    != self.reported_mode()
            {
                let why = not_put_back(profile, None);
                let passes = self.confirmed_policy.passes_by();
                self.set_without_profile(why, step);
                return !passes;
            }
            return true;
        }
        !self.confirmed_policy.on_the_way() && !self.confirmed_policy.in_own_profile()
    }

    /// Codex refused to name the profile.
    pub(super) fn profile_refused(&mut self, error: &Value, step: &mut Step) {
        let Some(Switch {
            stage: Stage::Profile(profile),
            ..
        }) = &self.switch
        else {
            return;
        };
        let why = not_put_back(profile, error["message"].as_str());
        // The person can change the configuration, and it is read again.
        self.confirmed_policy.forget_profile();
        self.set_without_profile(why, step);
    }

    /// Tells that Codex answered with `error` to `mode`, unless another was
    /// chosen since, or Codex could take it once nothing runs.
    pub(super) fn tell_refused_mode(&self, mode: &str, error: &Value, step: &mut Step) {
        let chosen = !self.mode_unanswered()
            && self
                .switch
                .as_ref()
                .is_none_or(|switch| switch.mode() == mode);
        let at_rest =
            !self.activity.is_busy() && !self.turn_is_due() && !self.compaction_admission_pending();
        if chosen && at_rest && crate::chat::protocol::refuses_for_good(error) {
            step.events.push(Event::PermissionModeRefused(mode.into()));
        }
    }

    /// Codex refused the mode itself, which the caller tells.
    pub(super) fn mode_refused(&mut self, step: &mut Step) {
        if let Some(switch) = &mut self.switch
            && matches!(switch.stage, Stage::Waiting)
            && switch.ahead.is_some()
        {
            if !switch.went_ahead() {
                switch.ahead = None;
            } else if let Some(mode) = self.mode_without_profile() {
                self.go_back_to(mode, step);
            } else {
                self.mode_not_taken(step);
            }
            return;
        }
        if let Some(Switch {
            stage: Stage::Mode(refused),
            mode,
            ..
        }) = &self.switch
        {
            if refused == mode {
                self.mode_not_taken(step);
            } else {
                // Another was chosen since.
                self.switch_to(Stage::Waiting);
            }
        }
    }

    /// The mode the thread is to have by what was asked for last, whether or not
    /// Codex has answered.
    pub(super) fn mode_asked_last(&self) -> Option<&str> {
        let switching = self.switch.as_ref().map(Switch::mode);
        let unanswered = || {
            let asked = self
                .pending
                .iter()
                .filter_map(|(id, pending)| match pending {
                    Pending::PermissionMode { mode, .. } => Some(((id.len(), id), mode.as_str())),
                    _ => None,
                });
            asked.max_by_key(|(order, _)| *order).map(|(_, mode)| mode)
        };
        switching
            .or_else(unanswered)
            .or_else(|| self.mode_that_stays())
    }

    /// The mode Codex took last, whether or not it has reported that.
    fn mode_that_stays(&self) -> Option<&str> {
        let taken = self.mode_unreported.as_ref().map(|(mode, _)| mode.as_str());
        taken.or(self.reported_mode())
    }

    /// The mode Codex took before it refused another, where the profile is
    /// still to follow that.
    fn mode_without_profile(&self) -> Option<String> {
        self.mode_that_stays()
            .filter(|mode| permission_settings(mode).is_some() && !gives_full_access(mode))
            .filter(|_| {
                self.unconfirmed.is_none()
                    && self.confirmed_policy.left_profile()
                    && self.confirmed_policy.profile_to_name() != Some(None)
            })
            .map(str::to_owned)
    }

    /// Codex refused the mode chosen last, so the change goes on for `mode`,
    /// which it has. What was kept back was meant for the other, and waits on
    /// only where that allows more.
    fn go_back_to(&mut self, mode: String, step: &mut Step) {
        if let Some((approval, sandbox)) = permission_settings(&mode) {
            self.confirmed_policy.ask(approval, sandbox);
        }
        self.switch_to(Stage::Waiting);
        let Some(switch) = &mut self.switch else {
            return;
        };
        switch.ahead = Some(mode.clone());
        let refused = std::mem::replace(&mut switch.mode, mode.clone());
        if allows_more(&refused, &mode) {
            self.let_recorded_go(&refused, step);
            self.goal_rests_for(mode);
            return;
        }
        let held = std::mem::take(&mut switch.held);
        self.let_recorded_go(&refused, step);
        self.goal_rests_on(step);
        self.goal_stays_stopped(held.iter().any(sets_goal), step);
        for frame in held {
            self.refuse_held(&frame, NOT_SENT, step);
        }
    }

    fn set_without_profile(&mut self, why: String, step: &mut Step) {
        if let Err(why) = self.go_without_profile(why, step) {
            self.give_up_switch(&why, step);
        }
    }

    fn give_up_switch(&mut self, why: &str, step: &mut Step) {
        if let Some(mode) = self.mode_not_taken(step) {
            step.events.push(session_notice(goes_on_without(&mode)));
            return;
        }
        step.events.push(Event::Error {
            message: crate::chat::failure::permission::mode_not_changed(why),
            fatal: false,
        });
    }

    /// The chat goes on without `mode`. Where nobody chose that, whoever offered
    /// it is told, also where Codex said nothing or could take it later: offered
    /// again, it would count as the person's choice.
    fn let_recorded_go(&mut self, mode: &str, step: &mut Step) {
        if let Some(recorded) = &mut self.recorded
            && recorded.is(mode)
            && !recorded.let_go
        {
            recorded.let_go = true;
            self.tell_let_go(step);
        }
    }

    /// Says that the recorded mode isn't taken, where it was let go. A mode that
    /// shows afterwards would otherwise make the chat forget that.
    pub(super) fn tell_let_go(&self, step: &mut Step) {
        if let Some(recorded) = &self.recorded
            && recorded.let_go
            && self.permission_mode.as_deref() != Some(recorded.mode.as_str())
        {
            let mode = recorded.mode.clone();
            step.events.push(Event::PermissionModeRefused(mode));
        }
    }

    /// Ends a change whose mode Codex didn't take. What was kept back is
    /// refused, but goes out where the thread has a mode that allows less, or
    /// where nobody chose the other. Gives that then.
    fn mode_not_taken(&mut self, step: &mut Step) -> Option<String> {
        let mode = self.switch.as_ref()?.mode.clone();
        // What the thread has isn't confirmed, so nothing goes on in that.
        if self.unconfirmed.is_some() {
            self.let_recorded_go(&mode, step);
            self.end_switch(NOT_SENT, step);
            return None;
        }
        if let Some(recorded) = &self.recorded
            && recorded.is(&mode)
            && !recorded.launch_asked
        {
            // Nothing the profile's own mode allows goes beyond full access, but
            // it can go beyond what a project that is off leaves of that.
            if recorded.launch.as_deref().is_some_and(gives_full_access) && self.has_its_limits() {
                self.confirmed_policy.stays();
            }
            self.wait_no_longer();
            self.awaited_mode = None;
            self.show_mode_it_has(step);
            if let Some(has) = self.reported_mode().map(str::to_owned) {
                self.tell_stays_without(&has, step);
            }
            self.let_recorded_go(&mode, step);
            let held = self.switch.take().map(|switch| switch.held);
            step.writes.extend(held.into_iter().flatten());
            self.set_goal_going(step);
            self.keep_back(step);
            self.settle_begun(&step.writes);
            return Some(mode);
        }
        let stays = self
            .mode_that_stays()
            .filter(|stays| allows_more(&mode, stays) && !self.confirmed_policy.on_the_way())
            .map(str::to_owned);
        let Some(stays) = stays else {
            self.goal_stays_stopped(self.holds_a_goal(), step);
            self.end_switch(NOT_SENT, step);
            return None;
        };
        let sought = self
            .switch
            .as_ref()
            .is_some_and(|switch| switch.without.is_some());
        if !sought && self.mode_without_profile().is_some() {
            // The profile is still to follow the mode that stays.
            self.wait_no_longer();
            self.show_mode_it_has(step);
            self.go_back_to(stays, step);
            self.go_on_switching(step);
        } else {
            self.stay_in(stays, step);
        }
        None
    }

    /// Codex has `mode`, so what was kept back goes out once that is in force.
    fn stay_in(&mut self, mode: String, step: &mut Step) {
        self.wait_no_longer();
        self.tell_stays_without(&mode, step);
        if let Some(switch) = &mut self.switch {
            switch.mode.clone_from(&mode);
            switch.ahead = None;
        }
        self.switch_to(Stage::Mode(mode.clone()));
        self.goal_rests_for(mode);
        self.show_mode_it_has(step);
        self.go_on_switching(step);
    }

    /// A goal that rests goes on in `mode`.
    fn goal_rests_for(&mut self, mode: String) {
        if self.goals.waits() {
            self.awaited_mode = Some(mode);
            self.awaited_is_most = false;
        }
    }

    /// Whatever Codex may still answer for a mode is no longer waited for.
    fn wait_no_longer(&mut self) {
        for pending in self.pending.values_mut() {
            if matches!(pending, Pending::PermissionMode { .. }) {
                *pending = Pending::ReportedMode;
            }
        }
        self.settle_refused();
    }

    /// The thread was opened in `mode`, and is held to the limits of a project
    /// that is off.
    pub(super) fn opened_in(&mut self, mode: Option<&str>) {
        if let Some(recorded) = &mut self.recorded {
            let mode = mode.map(str::to_owned);
            recorded.launch = match &self.trust {
                Some(trust) => mode.map(|mode| mode_within(trust, mode)),
                None => mode,
            };
        }
    }

    /// Whether the thread does no more than those limits.
    fn has_its_limits(&self) -> bool {
        self.trust.as_ref().is_none_or(|trust| {
            self.confirmed_policy
                .settings()
                .is_some_and(|(approval, sandbox)| {
                    beyond_limits(trust, approval, &sandbox["type"]).is_empty()
                })
        })
    }

    /// The mode the thread was opened in, to ask for again.
    fn launch_to_ask_for(&mut self) -> Option<String> {
        // That is for the person to choose where the thread has another.
        if self.unconfirmed.is_some() {
            return None;
        }
        let recorded = self.recorded.as_mut()?;
        let launch = recorded.launch.clone()?;
        recorded.launch_asked = true;
        Some(launch)
    }

    /// The chat shows the mode the thread has now, but none where that only
    /// came with the profile, since what shows counts as chosen. Until the
    /// thread's settings are confirmed, it stays with what it shows.
    fn show_mode_it_has(&mut self, step: &mut Step) {
        if self.unconfirmed.is_none()
            && let Some((approval, sandbox)) = self.confirmed_policy.settings()
        {
            let mode = (!self.confirmed_policy.on_the_way())
                .then(|| permission_mode(approval, sandbox))
                .flatten();
            if mode.as_deref() != self.reported_mode() {
                self.mode_reported(mode, step);
            }
        }
    }

    /// Ends the change where it is. What was kept back is refused.
    pub(super) fn end_switch(&mut self, refusal: &str, step: &mut Step) {
        let Some(switch) = self.switch.take() else {
            return;
        };
        if !self.local_queue.is_empty() {
            let caps_before = self.capabilities();
            self.local_queue_state
                .escalate(super::LocalQueueState::ForReader);
            self.publish_queue_capabilities(caps_before, step);
        }
        self.show_mode_it_has(step);
        self.tell_unconfirmed(step);
        if self.unconfirmed.is_none() {
            self.goal_rests_on(step);
        } else {
            // One that rests goes on with the mode that the person is asked for.
            // One that was kept back begins no turn in another.
            self.goal_stays_stopped(switch.held.iter().any(sets_goal), step);
        }
        for frame in switch.held {
            self.refuse_held(&frame, refusal, step);
        }
        self.keep_back(step);
    }

    /// The settings of a thread that was opened with others are confirmed now.
    /// Codex reports no mode that the thread already had, so that is shown.
    fn show_confirmed(&mut self, step: &mut Step) {
        if self.unconfirmed.take().is_some()
            && let Some((approval, sandbox)) = self.confirmed_policy.settings()
        {
            let mode = permission_mode(approval, sandbox);
            if mode.as_deref() != self.reported_mode() && self.switches_to(mode.as_deref()) {
                self.mode_reported(mode, step);
            }
        }
    }

    /// Whether `mode` is the one the thread is being set to.
    pub(super) fn switches_to(&self, mode: Option<&str>) -> bool {
        self.switch.as_ref().is_some_and(|switch| {
            mode.and_then(permission_settings) == permission_settings(&switch.mode)
        })
    }

    /// Whether the thread was left in a mode that only came with the profile,
    /// or that isn't confirmed since it was opened.
    fn left_without_mode(&self) -> bool {
        self.switch.is_none()
            && (self.unconfirmed.is_some()
                || self.confirmed_policy.on_the_way()
                    // Taken, and not yet reported.
                    && self.mode_unreported.is_none())
    }

    /// Answers a request that Codex never got as if it had refused it.
    fn refuse_held(&mut self, frame: &Value, refusal: &str, step: &mut Step) {
        let answer = json!({"id":frame["id"],"error":{"code":-32000,"message":refusal}});
        match self.receive_frame(answer) {
            Ok(refused) => {
                step.events.extend(refused.events);
                step.writes.extend(refused.writes);
                if refused.prompt_acknowledgement.is_some() {
                    step.prompt_acknowledgement = refused.prompt_acknowledgement;
                }
                if refused.compaction.is_some() {
                    step.compaction = refused.compaction;
                }
            }
            Err(error) => tracing::debug!(%error, "Could not refuse a held Codex request"),
        }
    }

    /// A stop ends what is still kept back, or it would start after the stop.
    pub(super) fn stop_held(&mut self, step: &mut Step) -> bool {
        let Some(switch) = &mut self.switch else {
            return false;
        };
        let (stopped, held): (Vec<_>, Vec<_>) = std::mem::take(&mut switch.held)
            .into_iter()
            .partition(|frame| frame["method"] != "thread/fork");
        switch.held = held;
        if !stopped.is_empty() {
            self.withhold_text_for_goal();
        }
        for frame in &stopped {
            let refusal = if sets_goal(frame) {
                "stopped before Codex had the goal"
            } else {
                "stopped before Codex had it"
            };
            self.refuse_held(frame, refusal, step);
        }
        !stopped.is_empty()
    }

    /// Keeps back what in `step` begins a turn while the mode changes, and
    /// refuses it where the thread was left without the mode.
    pub(super) fn keep_back(&mut self, step: &mut Step) {
        if step.writes.iter().any(begins_work) {
            self.load_for_work(step);
        }
        if self.left_without_mode()
            && step.writes.iter().any(begins_work)
            && let Some(launch) = self.launch_to_ask_for()
        {
            let (held, writes): (Vec<_>, Vec<_>) = std::mem::take(&mut step.writes)
                .into_iter()
                .partition(begins_work);
            step.writes = writes;
            let mut switch = Switch::new(launch.clone(), Stage::Waiting);
            switch.held = held;
            self.switch = Some(switch);
            self.switch_mode(launch, step);
        }
        // What a refusal lets go next is refused as well.
        while self.left_without_mode() && step.writes.iter().any(begins_work) {
            let (refused, writes): (Vec<_>, Vec<_>) = std::mem::take(&mut step.writes)
                .into_iter()
                .partition(begins_work);
            step.writes = writes;
            for frame in &refused {
                self.refuse_held(frame, NO_MODE, step);
            }
        }
        if self.switch.is_none()
            && let Some(mode) = self.mode_awaits_quiet().map(str::to_owned)
            && step.writes.iter().any(begins_work)
        {
            // It could join a turn that begins by itself in the mode before.
            self.switch = Some(Switch::new(mode.clone(), Stage::Mode(mode)));
        }
        let passes = self.queue_takes_more();
        if let Some(switch) = &mut self.switch {
            let (held, writes): (Vec<_>, Vec<_>) = std::mem::take(&mut step.writes)
                .into_iter()
                .partition(|frame| begins_work(frame) && !(passes && joins_queue(frame)));
            step.writes = writes;
            switch.held.extend(held);
        }
        self.settle_begun(&step.writes);
    }

    /// What goes out begins turns, which have the mode where that is in force.
    fn settle_begun(&mut self, writes: &[Value]) {
        if writes
            .iter()
            .any(|frame| begins_work(frame) && frame["method"] != "thread/fork")
        {
            self.settle_sent();
        }
    }

    /// Whether `command` can be sent, or be kept back until the mode is there.
    pub(super) fn takes_work(&self, command: &Command) -> Result<(), String> {
        match command {
            Command::Prompt { text, .. } | Command::Slash { command: text }
                if super::goal::arguments(text).is_some() =>
            {
                if chat::rests_codex_goal(text) && !self.holds_a_goal() {
                    return Ok(());
                }
            }
            Command::Prompt {
                mode: PromptMode::Steer,
                ..
            } if self.turn_missed_the_mode() => return Err(EARLIER_MODE.into()),
            _ => {}
        }
        self.keeps_another()
    }

    /// Each kept back is answered by itself, so there is one at a time.
    pub(super) fn keeps_another(&self) -> Result<(), String> {
        match &self.switch {
            Some(switch) if !switch.held.is_empty() => Err(ONE_AT_A_TIME.into()),
            _ => Ok(()),
        }
    }

    /// Refuses `command` where it would begin something in a mode that only
    /// came with the profile.
    pub(super) fn has_mode_for(&self, command: &Command) -> Result<(), String> {
        let begins = match command {
            Command::Prompt { text, .. } | Command::Slash { command: text } => {
                !chat::rests_codex_goal(text)
            }
            Command::StartQueued { .. }
            | Command::SendQueuedNow
            | Command::Compact
            | Command::Branch { .. }
            | Command::ResumeAfterLogin { .. } => true,
            _ => false,
        };
        // Without a choice it goes on in the mode the thread was opened in.
        let goes_on = self.recorded.is_some() && self.unconfirmed.is_none();
        if begins && self.left_without_mode() && !goes_on {
            return Err(NO_MODE.into());
        }
        Ok(())
    }

    /// When the change goes on, or is given up, without another frame.
    pub(super) fn switch_deadline(&self) -> Option<Instant> {
        let switch = self.switch.as_ref().filter(|_| !self.unloaded)?;
        // What waits for a turn's end has all the time that takes.
        if matches!(&switch.stage, Stage::Mode(taken) if *taken == switch.mode)
            && (!self.mode_unanswered()
                // Its report says as much as an answer.
                || self.mode_settles() && self.reported_mode() == Some(switch.mode.as_str()))
            && !self.mode_in_force()
        {
            return None;
        }
        if matches!(switch.stage, Stage::Waiting)
            && switch.without.is_none()
            && self.turn_is_due()
            && !self.goal_goes_on(self.holds_a_goal())
            // Once answered, one that went ahead has until then to be reported.
            && (!self.earlier_mode_pending()
                || switch.went_ahead() && !self.mode_unanswered())
            && !self.stop_unconfirmed()
            && !self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::Config))
        {
            return None;
        }
        if let Some(from) = switch.idle_from
            && matches!(switch.stage, Stage::Waiting)
            && !switch.quiet
            && self.queue_goes_on()
        {
            return Some(switch.until.min(from + QUIET));
        }
        let reported = match (&switch.stage, &self.mode_unreported) {
            (Stage::Waiting, Some((_, taken))) if taken.elapsed() < MODE_REPORT_WAIT => {
                Some(*taken + MODE_REPORT_WAIT)
            }
            _ => None,
        };
        Some(reported.map_or(switch.until, |at| at.min(switch.until)))
    }

    pub(super) fn switch_overdue(&mut self, now: Instant) -> Option<Step> {
        if self.switch_deadline()? > now {
            return None;
        }
        let mut step = Step::default();
        if let Some(switch) = &mut self.switch {
            switch.quiet |= switch.idle_from.is_some_and(|from| from + QUIET <= now);
        }
        self.go_on_switching(&mut step);
        // Still where it was, it has waited long enough.
        if let Some(switch) = &self.switch
            && switch.until <= now
        {
            if matches!(&switch.stage, Stage::Mode(taken) if *taken == switch.mode)
                && !self.mode_unanswered()
            {
                // The mode is there, and only a stop is still unanswered.
                self.end_switch(STILL_STOPPING, &mut step);
                return Some(step);
            }
            if matches!(switch.stage, Stage::Waiting) {
                self.goal_never_rested(&mut step);
            }
            let Some(switch) = &self.switch else {
                return Some(step);
            };
            match &switch.stage {
                Stage::Profile(profile) => {
                    let why = not_put_back(profile, None);
                    self.set_without_profile(why, &mut step);
                }
                Stage::Mode(taken) if *taken == switch.mode => {
                    self.give_up_switch(UNANSWERED, &mut step);
                }
                // The stop it waited for didn't pause the goal.
                Stage::Waiting if switch.stopping && !self.stop_unconfirmed() => {
                    self.set_without_profile(GOAL_GOES_ON.into(), &mut step);
                }
                // Another mode was chosen since the one Codex doesn't answer.
                Stage::Waiting | Stage::Mode(_) => {
                    self.set_without_profile(PROFILE_WAITED.into(), &mut step);
                }
            }
        }
        Some(step)
    }

    pub(super) fn mode_unanswered(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::PermissionMode { .. }))
    }

    /// Whether Codex has yet to report a mode it was asked for.
    pub(super) fn earlier_mode_pending(&self) -> bool {
        self.mode_unanswered()
            || self
                .mode_unreported
                .as_ref()
                .is_some_and(|(_, taken)| taken.elapsed() < MODE_REPORT_WAIT)
    }
}

#[cfg(test)]
mod tests;
