//! What a process that ends in the middle of a change of permission mode leaves
//! for the next one of the same thread.
//!
//! Codex saves the thread's settings and its goal, but not that the person's
//! own permission profile was still to be put back, nor that a goal is paused
//! only until the mode is there. So the chat tells both as they are, cagents
//! keeps that with the conversation, and the next process is told before it
//! takes the thread up. It names the profile first and then the mode, and sets
//! exactly that goal going, unless anyone has changed it since.
//!
//! The process that made a [fork](super::fork) archives it for a moment, and
//! can end before it is back. The fork's own process is told, and brings it back
//! once where Codex refuses it as archived. Any other archived chat stays as
//! the person left it.
//!
//! A turn can go on under the next process, on a server that was kept. Codex
//! doesn't say what access it was given, so that is told as well.
use super::{Codex, Event, Pending, Step, Value, json};

/// The profile to put back, by its name where that is known, and the
/// [identity](super::goal::identity) of the goal to set going. With them whether
/// the thread is a fork that can still be `archived`. Empty for none of that.
pub(super) fn told(profile: Option<Option<&str>>, goal: Option<Value>, archived: bool) -> String {
    if profile.is_none() && goal.is_none() && !archived {
        return String::new();
    }
    let mut left = json!({"profile":profile.map(|id| json!({"id":id})),"goal":goal});
    if archived {
        left["unarchive"] = json!(true);
    }
    left.to_string()
}

/// `left` with the turns that were [given](super::mode_ahead) access.
fn with_given(left: String, given: Option<Value>) -> String {
    let Some(given) = given else {
        return left;
    };
    let mut left = serde_json::from_str(&left).unwrap_or_else(|_| json!({}));
    left["given"] = given;
    left.to_string()
}

/// Whether Codex refused what it was asked of a thread because that is archived.
fn is_archived(error: &Value) -> bool {
    let message = error["message"].as_str().unwrap_or_default();
    message.contains("is archived")
}

impl Codex {
    /// Takes `left` as [`Codex::left_to_do`] gave it.
    pub(super) fn take_over_left(&mut self, left: &str) {
        let Ok(value) = serde_json::from_str::<Value>(left) else {
            return;
        };
        if value["profile"].is_object() {
            let name = value["profile"]["id"].as_str().map(str::to_owned);
            self.confirmed_policy.owe_profile(name);
        }
        if value["goal"].is_object() {
            self.goals.take_over(value["goal"].clone());
        }
        self.unarchives = value["unarchive"] == true;
        self.take_over_given(&value["given"]);
        // Kept as it is until this process has something else to say.
        self.left_told = left.to_owned();
    }

    /// Empty where nothing is left.
    fn left_to_do(&self) -> String {
        let profile = self.confirmed_policy.left_to_put_back();
        let goal = self.goals.left_resting();
        with_given(told(profile, goal, self.unarchives), self.given_left())
    }

    /// Codex refused `asked`, which opens the thread, with `error`. Brings a fork
    /// back that was left archived, to ask again after that. Returns whether it
    /// does.
    pub(super) fn unarchives_for(
        &mut self,
        asked: &Pending,
        error: &Value,
        step: &mut Step,
    ) -> Result<bool, String> {
        let opens = matches!(
            asked,
            Pending::LeftQueue
                | Pending::LeftGoal { .. }
                | Pending::LeftGoalPause { .. }
                | Pending::Attach { .. }
        );
        if !opens || !is_archived(error) || !std::mem::take(&mut self.unarchives) {
            return Ok(false);
        }
        self.call(
            step,
            "thread/unarchive",
            json!({"threadId":self.thread}),
            Pending::Unarchive(Box::new(asked.clone())),
        )?;
        Ok(true)
    }

    /// The fork is back, and goes on opening with what was `asked` before.
    pub(super) fn open_unarchived(
        &mut self,
        asked: Pending,
        step: &mut Step,
    ) -> Result<(), String> {
        match asked {
            Pending::Attach { renamed, .. } => self.attach(renamed, step),
            Pending::LeftQueue => self.list_left_queue(step),
            _ => self.read_left_goal(step),
        }
    }

    /// A stopped process cannot still have a turn with extra access. Its
    /// thread may already be disconnected, so preserve exactly the other
    /// obligations we last published, including any still to be taken up.
    pub(super) fn clear_given_at_exit(&mut self, step: &mut Step) {
        self.given.clear();
        if let Ok(Value::Object(mut left)) = serde_json::from_str(&self.left_told)
            && left.remove("given").is_some()
        {
            self.left_told = if left.is_empty() {
                String::new()
            } else {
                Value::Object(left).to_string()
            };
            step.events.push(Event::LeftToDo(self.left_told.clone()));
        }
    }

    /// Tells what is left to do where that has changed.
    pub(super) fn tell_left_to_do(&mut self, step: &mut Step) {
        // A chat that only shows its thread has yet to take that up.
        if !self.ready || self.is_child || self.unloaded {
            return;
        }
        let left = self.left_to_do();
        if left != self.left_told {
            self.left_told.clone_from(&left);
            step.events.push(Event::LeftToDo(left));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::adapter;
    use super::super::*;

    const PROFILE: &str = "mine";

    /// The daemon doesn't ask a helper for it; see
    /// [`Handle::left_to_do`](crate::chat::runtime::Handle::left_to_do).
    #[test]
    fn codex_which_alone_says_what_is_left_runs_in_no_helper() {
        assert!(!crate::chat::supports_retained_json_lines(
            crate::agent::Provider::Codex
        ));
    }

    fn sent<'a>(step: &'a Step, method: &str) -> Vec<&'a Value> {
        step.writes
            .iter()
            .filter(|frame| frame["method"] == method)
            .collect()
    }

    fn told(step: &Step) -> Option<&str> {
        step.events.iter().rev().find_map(|event| match event {
            Event::LeftToDo(left) => Some(left.as_str()),
            _ => None,
        })
    }

    fn answer(codex: &mut Codex, request: &Value, result: Value) -> Step {
        codex
            .receive(json!({"id":request["id"],"result":result}))
            .unwrap()
    }

    fn report(codex: &mut Codex, approval: &str, sandbox: &str, profile: Option<&str>) -> Step {
        codex
            .receive(
                json!({"method":"thread/settings/updated","params":{"threadId":"thread-exact",
                "threadSettings":{"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox},
                    "activePermissionProfile":profile.map(|id| json!({"id":id}))}}}),
            )
            .unwrap()
    }

    fn goal(status: &str) -> Value {
        json!({"threadId":"thread-exact","objective":"Fix the build","status":status,
            "createdAt":7})
    }

    fn turn(codex: &mut Codex, boundary: &str, status: &str) -> Step {
        codex
            .receive(
                json!({"method":boundary,"params":{"threadId":"thread-exact",
                "turn":{"id":"running","status":status,"items":[]}}}),
            )
            .unwrap()
    }

    /// A process that takes over `left`, on a server that was kept and has the
    /// thread in `sandbox`, with `status` for its goal. Gives it once it takes
    /// input, with what it asked for by then.
    fn next(
        left: &str,
        awaited: Option<&str>,
        sandbox: &str,
        status: Option<&str>,
    ) -> (Codex, Step) {
        let mut codex = adapter();
        if let Some(mode) = awaited {
            codex.await_permission_mode(mode);
        }
        opens(codex, left, sandbox, status)
    }

    fn opens(mut codex: Codex, left: &str, sandbox: &str, status: Option<&str>) -> (Codex, Step) {
        codex.take_over(left);
        let home = codex.expected_home.clone();
        codex.retained_identity = Some(ServerIdentity {
            user_agent: "codex".into(),
            canonical_home: home.clone(),
            reported_home: home.to_str().unwrap().into(),
        });
        let initialize = codex.initialize().unwrap();
        let mut step = answer(
            &mut codex,
            &initialize.writes[0],
            json!({"userAgent":"codex","codexHome":home}),
        );
        let get = sent(&step, "thread/goal/get")
            .first()
            .map(|get| (*get).clone());
        if let Some(get) = get {
            step = answer(&mut codex, &get, json!({"goal":status.map(goal)}));
        }
        let config = json!({"result":{"config":{"default_permissions":PROFILE},"layers":[]}});
        let step = answer_until_resume(&mut codex, step, &config).unwrap();
        let mut last = Step::default();
        for (method, result) in [
            (
                "thread/resume",
                json!({"thread":{"id":"thread-exact","canAcceptDirectInput":true,
                        "status":{"type":"idle"}},
                    "approvalPolicy":"on-request","sandbox":{"type":sandbox},
                    "activePermissionProfile":null,"model":"model"}),
            ),
            ("skills/list", json!({"data":[]})),
        ] {
            let request = sent(&step, method)[0].clone();
            let after = answer(&mut codex, &request, result);
            last.writes.extend(after.writes);
            last.events.extend(after.events);
        }
        assert!(codex.ready);
        // Nothing waits in Codex's queue.
        let list = sent(&last, "thread/queue/list")[0].clone();
        let after = answer(&mut codex, &list, json!({"data":[],"nextCursor":null}));
        last.writes.extend(after.writes);
        last.events.extend(after.events);
        (codex, last)
    }

    /// Codex names the profile as `step` asks, and takes the mode after it.
    fn put_back(codex: &mut Codex, step: &Step) -> Step {
        let updates = sent(step, "thread/settings/update");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0]["params"]["permissions"], PROFILE);
        answer(codex, updates[0], json!({}));
        let named = report(codex, "on-request", "workspaceWrite", Some(PROFILE));
        let mode = sent(&named, "thread/settings/update")[0].clone();
        assert_eq!(mode["params"]["sandboxPolicy"]["type"], "readOnly");
        answer(codex, &mode, json!({}));
        report(codex, "on-request", "readOnly", None)
    }

    /// A process in full access, which has the profile to put back once the
    /// turn that runs has ended.
    fn changing() -> (Codex, String) {
        let mut codex = adapter();
        codex
            .confirmed_policy
            .config_read(&json!({"config":{"default_permissions":PROFILE}}), false);
        report(&mut codex, "never", "dangerFullAccess", None);
        codex.confirmed_policy.attached(&json!({
            "approvalPolicy":"never","sandbox":{"type":"dangerFullAccess"},
            "activePermissionProfile":null}));
        turn(&mut codex, "turn/started", "inProgress");
        let chosen = codex
            .command(Command::SetPermissionMode {
                mode: "readOnly".into(),
            })
            .unwrap();
        assert_eq!(told(&chosen), None, "it still has full access");
        answer(&mut codex, &chosen.writes[0], json!({}));
        let reported = report(&mut codex, "on-request", "readOnly", None);
        let left = told(&reported).unwrap().to_owned();
        assert_eq!(
            serde_json::from_str::<Value>(&left).unwrap(),
            json!({"profile":{"id":PROFILE},"goal":null})
        );
        (codex, left)
    }

    #[test]
    fn a_process_that_ends_before_the_profile_is_back_leaves_it_to_the_next() {
        let (mut codex, left) = changing();
        let ended = turn(&mut codex, "turn/completed", "completed");
        put_back(&mut codex, &ended);
        assert_eq!(codex.left_told, "", "it is done");

        // The next one names it, and then the mode, before anything begins.
        for awaited in [Some("readOnly"), None] {
            let (mut codex, opened) = next(&left, awaited, "readOnly", None);
            assert_eq!(told(&opened), None, "it is as it was");
            let message = codex
                .command(Command::Prompt {
                    text: "Go on".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                })
                .unwrap();
            assert!(sent(&message, "turn/start").is_empty());
            put_back(&mut codex, &opened);
            assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));
            assert!(!codex.mode_pending());
            assert_eq!(codex.left_told, "");
        }

        // The most it may have doesn't widen what it was opened in.
        let mut codex = adapter();
        codex.await_permission_mode("workspaceWrite");
        codex.awaited_mode_is_most();
        let (mut codex, opened) = opens(codex, &left, "readOnly", None);
        put_back(&mut codex, &opened);
        assert_eq!(codex.permission_mode.as_deref(), Some("readOnly"));

        // Nothing is left of it in full access, which the next was opened in.
        let (codex, opened) = next(&left, None, "dangerFullAccess", None);
        assert!(sent(&opened, "thread/settings/update").is_empty());
        assert_eq!(codex.left_told, "");
    }

    #[test]
    fn a_goal_that_rests_as_its_process_ends_goes_on_in_the_next() {
        let mut codex = adapter();
        codex
            .confirmed_policy
            .config_read(&json!({"config":{}}), false);
        report(&mut codex, "never", "dangerFullAccess", None);
        let tell = |codex: &mut Codex, status: &str| {
            codex
                .receive(json!({"method":"thread/goal/updated","params":{
                    "threadId":"thread-exact","turnId":null,"goal":goal(status)}}))
                .unwrap()
        };
        tell(&mut codex, "active");
        let pause = codex
            .command(Command::SetPermissionMode {
                mode: "readOnly".into(),
            })
            .unwrap();
        let left = told(&pause).unwrap().to_owned();
        assert_eq!(
            serde_json::from_str::<Value>(&left).unwrap(),
            json!({"profile":null,"goal":{"createdAt":7,"objective":"Fix the build"}})
        );

        let (_, opened) = next(&left, None, "readOnly", Some("paused"));
        let on = sent(&opened, "thread/goal/set");
        assert_eq!(on.len(), 1);
        assert_eq!(on[0]["params"]["status"], "active");
        // The mode isn't there yet.
        let (mut codex, opened) = next(&left, Some("readOnly"), "dangerFullAccess", Some("paused"));
        assert!(sent(&opened, "thread/goal/set").is_empty());
        assert_eq!(codex.left_told, left);
        // The person's stop ends that.
        let stopped = codex.interrupt_by_reader().unwrap();
        assert_eq!(told(&stopped), Some(""));

        // Somebody else changed it since, or it has finished.
        let other = r#"{"goal":{"createdAt":8,"objective":"Fix the build"},"profile":null}"#;
        for (left, status) in [(other, "paused"), (left.as_str(), "complete")] {
            let (codex, opened) = next(left, None, "readOnly", Some(status));
            assert!(sent(&opened, "thread/goal/set").is_empty(), "{status}");
            assert_eq!(codex.left_told, "", "{status}");
        }
    }
}
