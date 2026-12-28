//! What a thread last confirmed it may do, so a chat whose server crashed can
//! ask its next server for exactly that.
//!
//! Codex saves a thread's settings with it, but a new server doesn't restore
//! all of them: 0.177.1 brings a thread changed to `workspaceWrite` back as
//! `readOnly`, and drops its fast tier. So they are asked for by name, and what
//! the server took up is checked before the thread gets any input.
//!
//! It also saves what was queued, and a new server runs that as soon as the
//! thread resumes. The stopped chat still holds those messages, and the window
//! gives them back to the person once the chat runs again. So they are taken
//! out of the queue before the thread resumes; should it then not, the stopped
//! chat keeps them.
//!
//! The same goes for a goal it was working on: a new server starts a turn for
//! an active one before anyone has seen what the thread resumed with. So the
//! goal rests until that was checked.
use super::{
    Codex, Pending, SANDBOXES, Step, Value, array, json,
    resume_settings::{QUEUED, ResumeSettings},
    string,
};
use crate::project_trust::CodexTrust;
use std::collections::BTreeSet;

/// What the next server must answer with, or the conversation stays closed.
#[derive(Clone)]
pub struct ThreadPolicy {
    approval: Value,
    sandbox: Value,
    /// Who answers an approval; absent before Codex could name one.
    reviewer: Value,
    tier: Value,
    /// The permission profile in use. One a person defined can deny more than
    /// `sandbox` tells, and asking for the sandbox would replace it.
    profile: Value,
    /// The person had stopped the goal, but Codex never answered.
    goal_stopped: bool,
}

impl ThreadPolicy {
    /// The policy an attach reply reports.
    fn attached(reply: &Value) -> Self {
        Self {
            approval: reply["approvalPolicy"].clone(),
            sandbox: reply["sandbox"].clone(),
            reviewer: reply["approvalsReviewer"].clone(),
            tier: reply["serviceTier"].clone(),
            profile: reply["activePermissionProfile"].clone(),
            goal_stopped: false,
        }
    }

    /// Whether a person defined the profile in use.
    fn custom(&self) -> bool {
        !self.profile.is_null() && !built_in(&self.profile["id"])
    }

    fn own_name(&self) -> Option<String> {
        self.custom()
            .then(|| self.profile["id"].as_str().map(str::to_owned))
            .flatten()
    }

    /// Whether the thread runs without what a profile of the person's own
    /// would deny.
    fn unrestricted(&self) -> bool {
        !self.custom()
            && !matches!(
                self.sandbox["type"].as_str(),
                Some("readOnly" | "workspaceWrite")
            )
    }

    /// What a request names to restore all of this policy, when it can.
    fn settings(&self) -> Option<ResumeSettings> {
        let named = |(_, sandbox): &(&str, &str)| self.sandbox["type"] == *sandbox;
        if self.custom() || self.approval.is_null() || !SANDBOXES.iter().any(named) {
            return None;
        }
        Some(ResumeSettings::of_policy(
            &self.approval,
            &self.reviewer,
            &self.sandbox,
            &[],
        ))
    }

    fn fast(&self) -> bool {
        // Asked for as `fast`, and reported as `priority` by later versions.
        matches!(self.tier.as_str(), Some("fast" | "priority"))
    }
}

/// Whether `sandbox` allows nothing beyond its name.
fn bare(sandbox: &Value) -> bool {
    sandbox["networkAccess"] != true
        && sandbox["writableRoots"]
            .as_array()
            .is_none_or(Vec::is_empty)
}

/// Whether `id` names a permission profile of Codex's own.
pub(super) fn built_in(id: &Value) -> bool {
    id.as_str().is_some_and(|id| id.starts_with(':'))
}

/// The permission profile a person defined that Codex selects for a thread it
/// opens in a project, from `read`, the result of a `config/read` there. `None`
/// when it selects none or one of its own, and an error when `read` can't tell.
///
/// A thread `trusts_project` when its own configuration says so. The read knows
/// nothing of that, so it has to include the layers: one of a project the
/// account doesn't trust is listed there, but left out of the config.
pub(super) fn own_profile(
    read: &Value,
    trusts_project: bool,
) -> Result<Option<&str>, &'static str> {
    const UNKNOWN: &str = "Codex didn't say which permission profile its configuration selects";
    if !read["config"].is_object() {
        return Err(UNKNOWN);
    }
    let mut selected = &read["config"]["default_permissions"];
    if trusts_project {
        // The highest comes first.
        let layers = read["layers"].as_array().ok_or(UNKNOWN)?;
        if let Some(layer) = layers
            .iter()
            .find(|layer| !layer["config"]["default_permissions"].is_null())
            && !layer["disabledReason"].is_null()
        {
            selected = &layer["config"]["default_permissions"];
        }
    }
    if selected.is_null() || built_in(selected) {
        return Ok(None);
    }
    selected.as_str().map(Some).ok_or(UNKNOWN)
}

/// The policy of the running thread, kept as Codex confirms it.
#[derive(Default)]
pub(super) struct ConfirmedPolicy {
    policy: Option<ThreadPolicy>,
    /// The approval policy and sandbox the person chose last. Codex reports
    /// quick choices one after another, so whatever it confirmed, the policy is
    /// known only while it is this one.
    chosen: Option<(String, &'static str)>,
    /// `chosen` was asked for and not confirmed since. Codex may or may not
    /// have taken it up.
    unconfirmed: bool,
    /// The thread had a profile a person defined. After a change of mode Codex
    /// names no profile, but still denies the paths that one denied, and
    /// nothing it reports tells. A resume that names a sandbox would drop them.
    custom: bool,
    /// The profile a person defined that the thread last had by name.
    named: Option<String>,
    /// The thread was in full access, or asked for it, since it had such a
    /// profile. A narrower mode doesn't bring back what that one denied.
    left: bool,
    /// The process before left the profile for this one to name.
    owed: bool,
    /// Full access was asked for, and Codex has neither taken nor refused it.
    leaves: bool,
    /// The mode of which the person was told that it is set without the
    /// profile.
    told_without: Option<String>,
    /// The thread was taken to that profile on the way to a mode it doesn't
    /// have yet. The mode it has meanwhile is nobody's choice.
    on_the_way: bool,
    config: Configured,
}

/// The profile a person defined that the config selects. A thread whose mode
/// was changed before it was opened here can have one that only the config
/// still shows.
#[derive(Default, PartialEq, Eq)]
enum Configured {
    #[default]
    Unknown,
    /// This version of Codex has no config to read, nor such profiles.
    Unsupported,
    Selects(Option<String>),
}

impl ConfirmedPolicy {
    pub(super) fn attached(&mut self, reply: &Value) {
        let policy = ThreadPolicy::attached(reply);
        *self = Self {
            // The same thread, attached to again, keeps what it denies.
            custom: self.custom || policy.custom(),
            named: policy.own_name().or(self.named.take()),
            left: policy.unrestricted() || (self.left && !policy.custom()),
            owed: self.owed && !policy.custom(),
            leaves: false,
            told_without: None,
            on_the_way: false,
            policy: Some(policy),
            chosen: None,
            unconfirmed: false,
            // Read beside the attach, it can be answered first.
            config: std::mem::take(&mut self.config),
        };
    }

    /// The process before left a profile of the person's own for this one to put
    /// back, by its name where that was known.
    pub(super) fn owe_profile(&mut self, name: Option<String>) {
        self.left = true;
        self.owed = true;
        self.named = name;
    }

    /// Whether that is still to be done, which it is from here on.
    pub(super) fn take_owed_profile(&mut self) -> bool {
        std::mem::take(&mut self.owed)
    }

    /// The profile that a process which ended now would leave for the next one
    /// to put back, by its name where that is known. In full access there is
    /// nothing to put back, and one the person was told is missing is theirs
    /// to choose again.
    pub(super) fn left_to_put_back(&self) -> Option<Option<&str>> {
        let policy = self.policy.as_ref()?;
        if !self.left || policy.custom() || policy.unrestricted() || self.told_without.is_some() {
            return None;
        }
        self.unless_none()
    }

    /// The profile that a fork of this thread is to have put back, likewise,
    /// where that has a mode that allows less than full access. `answer` is
    /// Codex's to the fork, which can have opened in the profile.
    pub(super) fn left_by_fork(&self, answer: &Value) -> Option<Option<&str>> {
        if !self.left_profile() || ThreadPolicy::attached(answer).custom() {
            return None;
        }
        self.unless_none()
    }

    /// The profile to name, unless there is known to be none.
    fn unless_none(&self) -> Option<Option<&str>> {
        match self.profile_to_name() {
            Some(None) => None,
            known => Some(known.flatten()),
        }
    }

    /// The config is about to be read, so what an earlier one said is over.
    pub(super) fn config_asked(&mut self) {
        self.config = Configured::Unknown;
    }

    /// Take the result of a `config/read`, as [`own_profile`] does.
    pub(super) fn config_read(&mut self, read: &Value, trusts_project: bool) {
        self.config = own_profile(read, trusts_project).map_or(Configured::Unknown, |id| {
            Configured::Selects(id.map(str::to_owned))
        });
    }

    /// Codex answered a `config/read` with `error`.
    pub(super) fn config_unread(&mut self, error: &Value) {
        if error["code"] == -32601 {
            self.config = Configured::Unsupported;
        }
    }

    /// Whether the thread left what the person's own profile denies, if there
    /// is one, or may be about to.
    pub(super) fn left_profile(&self) -> bool {
        self.left || self.leaves
    }

    /// Whether Codex last reported the thread in a profile of the person's own.
    pub(super) fn in_own_profile(&self) -> bool {
        self.policy.as_ref().is_some_and(ThreadPolicy::custom)
    }

    /// Whether the thread is known to have no profile of the person's own, now
    /// or earlier, nor the config to select one.
    pub(super) fn has_no_own_profile(&self) -> bool {
        self.policy.is_some() && !self.custom && !self.owed && self.profile_to_name() == Some(None)
    }

    /// Notes that what Codex last reported is only [on the way](Self::on_the_way)
    /// to the mode chosen, unless it is that. Returns whether it is.
    pub(super) fn passes_by(&mut self) -> bool {
        self.on_the_way = self.in_own_profile() || !self.as_chosen();
        if self.in_own_profile() {
            // Codex took it after whatever it was asked for before.
            self.leaves = false;
        }
        self.on_the_way
    }

    /// The thread keeps the mode it has, whatever was chosen.
    pub(super) fn stays(&mut self) {
        self.on_the_way = false;
        self.chosen = None;
        self.unconfirmed = false;
    }

    /// Whether the thread has a mode that only came with the profile.
    pub(super) fn on_the_way(&self) -> bool {
        self.on_the_way
    }

    /// The person's own profile to name when the thread leaves full access,
    /// `Some(None)` where there is none, and `None` where that isn't known.
    pub(super) fn profile_to_name(&self) -> Option<Option<&str>> {
        match &self.named {
            Some(named) => Some(Some(named.as_str())),
            None => self.selected(),
        }
    }

    /// The same where only the configuration tells.
    pub(super) fn selected(&self) -> Option<Option<&str>> {
        match &self.config {
            Configured::Unknown => None,
            Configured::Unsupported => Some(None),
            Configured::Selects(id) => Some(id.as_deref()),
        }
    }

    /// Codex doesn't take the profile by the name known here.
    pub(super) fn forget_profile(&mut self) {
        self.named = None;
        self.config = Configured::Unknown;
    }

    /// The approval policy and sandbox Codex last reported.
    pub(super) fn settings(&self) -> Option<(&Value, &Value)> {
        self.policy
            .as_ref()
            .map(|policy| (&policy.approval, &policy.sandbox))
    }

    /// Who answers an approval, as Codex last reported, where it names one.
    pub(super) fn reviewer(&self) -> Option<&Value> {
        self.policy
            .as_ref()
            .map(|policy| &policy.reviewer)
            .filter(|reviewer| !reviewer.is_null())
    }

    /// Whether the policy Codex last reported is the one chosen last.
    fn as_chosen(&self) -> bool {
        let Some((approval, sandbox)) = &self.chosen else {
            return true;
        };
        self.policy.as_ref().is_some_and(|policy| {
            policy.approval == approval.as_str() && policy.sandbox["type"] == *sandbox
        })
    }

    pub(super) fn ask(&mut self, approval: &str, sandbox: &'static str) {
        self.chosen = Some((approval.to_owned(), sandbox));
        self.unconfirmed = true;
    }

    /// Codex is asked for `sandbox` now. Until then the thread keeps what its
    /// profile denies, however often full access was chosen.
    pub(super) fn sent(&mut self, sandbox: &str) {
        if sandbox == "dangerFullAccess" {
            self.leaves = true;
            self.told_without = None;
        }
    }

    /// Codex refused full access, so the thread still has what it had.
    pub(super) fn full_access_refused(&mut self) {
        self.leaves = false;
    }

    /// Take `thread/settings/updated`, which names only what it reports.
    pub(super) fn updated(&mut self, settings: &Value) {
        let Some(policy) = &mut self.policy else {
            return;
        };
        for (key, held) in [
            ("approvalPolicy", &mut policy.approval),
            ("sandboxPolicy", &mut policy.sandbox),
            ("approvalsReviewer", &mut policy.reviewer),
            ("serviceTier", &mut policy.tier),
            ("activePermissionProfile", &mut policy.profile),
        ] {
            if let Some(value) = settings.get(key) {
                held.clone_from(value);
            }
        }
        self.custom |= policy.custom();
        self.named = policy.own_name().or(self.named.take());
        self.left = policy.unrestricted() || (self.left && !policy.custom());
        let own = policy.custom();
        if own {
            self.told_without = None;
        }
        let unrestricted = policy.unrestricted();
        self.leaves &= !unrestricted;
        let as_chosen = self.as_chosen();
        if as_chosen {
            self.unconfirmed = false;
        }
        if unrestricted || (as_chosen && !own) {
            self.on_the_way = false;
        }
    }

    /// Whether the person wasn't told yet that `mode` is set without the
    /// profile, which they are now.
    pub(super) fn first_told_without(&mut self, mode: &str) -> bool {
        self.told_without.replace(mode.to_owned()).as_deref() != Some(mode)
    }

    /// The person chose the mode shown again, to have the profile too.
    pub(super) fn tell_without_again(&mut self) {
        self.told_without = None;
    }

    /// Codex accepted the latest change asked for. It sends no update when the
    /// thread was already there, so that alone also confirms it. A sandbox
    /// with more than its name gives is still to be reset by an update.
    pub(super) fn accepted(&mut self) {
        self.left |= std::mem::take(&mut self.leaves);
        let Some(policy) = &self.policy else {
            return;
        };
        if bare(&policy.sandbox) && self.as_chosen() {
            self.unconfirmed = false;
        }
    }

    /// The most a subagent of the thread may be resumed with.
    pub(super) fn limit(&self) -> Option<ResumeSettings> {
        let policy = self.policy.as_ref()?;
        let mut limit =
            ResumeSettings::of_policy(&policy.approval, &policy.reviewer, &policy.sandbox, &[]);
        if policy.custom() {
            limit = limit.under(&policy.profile["id"], true);
        } else if self.custom && !policy.unrestricted() {
            limit = limit.under(&json!(self.named), false);
        }
        // A choice counts from the moment it is made where it allows less.
        let chosen = self.chosen.as_ref().filter(|_| self.unconfirmed);
        Some(match chosen {
            Some((approval, sandbox)) => limit.within(approval, sandbox),
            None => limit,
        })
    }

    /// The policy to ask the next server for, when it is known and asking can
    /// restore it.
    pub(super) fn stopped(&self, goal_stopped: bool) -> Option<ThreadPolicy> {
        self.policy
            .as_ref()
            .filter(|policy| {
                !self.unconfirmed
                    && !self.custom
                    && self.config == Configured::Selects(None)
                    && self.as_chosen()
                    && policy.settings().is_some()
            })
            .cloned()
            .map(|policy| ThreadPolicy {
                goal_stopped,
                ..policy
            })
    }
}

/// How a chat whose server crashed takes up its thread again.
pub(super) struct Restore {
    policy: ThreadPolicy,
    pub(super) settings: ResumeSettings,
    model: Option<String>,
    reasoning: Option<String>,
    /// The queued messages the stopped chat still holds for the person.
    held: BTreeSet<String>,
}

impl Restore {
    pub(super) fn new(
        policy: ThreadPolicy,
        model: Option<String>,
        reasoning: Option<String>,
        held: BTreeSet<String>,
    ) -> Option<Self> {
        Some(Self {
            settings: policy.settings()?,
            policy,
            model,
            reasoning,
            held,
        })
    }

    /// Asks for no more than the limits of `trust`, those of a project that is
    /// off.
    pub(super) fn keep_within(&mut self, trust: &CodexTrust) {
        self.settings = self.settings.clone().held_to(trust);
    }

    /// Asks for nothing but reading.
    pub(super) fn only_read(&mut self) {
        self.settings = self.settings.clone().only_reading();
    }

    /// Whether the goal stays paused after it, as a stop left it.
    pub(super) fn goal_stopped(&self) -> bool {
        self.policy.goal_stopped
    }

    pub(super) fn request(&self, params: &mut Value) {
        self.settings.name_in(params);
        params["serviceTier"] = json!(self.policy.fast().then_some("fast"));
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        if let Some(reasoning) = &self.reasoning {
            params["config"][super::REASONING_EFFORT_KEY] = json!(reasoning);
        }
    }

    /// Whether the thread came back at the speed it had. Its permission
    /// settings are compared as any resumed thread's are.
    pub(super) fn check(&self, reply: &Value) -> Result<(), String> {
        if self.policy.fast() || !ThreadPolicy::attached(reply).fast() {
            return Ok(());
        }
        Err(format!(
            "Codex reopened this conversation at another speed, so it was closed again. No message was sent to it. {OPEN_FROM_HISTORY}"
        ))
    }
}

/// Trying again asks for the same, so this is the way on when Codex won't
/// give it. Its history names the permissions alone.
const OPEN_FROM_HISTORY: &str = "To go on without its last model and speed, close this chat and open it again from its history, which keeps its permissions.";

/// What a person is told when Codex refuses, with `reason`, to resume a
/// crashed chat's thread as it was.
pub(super) fn resume_refused(reason: &str) -> String {
    format!(
        "{}. {OPEN_FROM_HISTORY}",
        reason.trim_end().trim_end_matches('.')
    )
}

/// Whether `error` says the server is too old to keep a queue. Codex answers a
/// method it doesn't know as a request it can't read.
pub(super) fn keeps_no_queue(error: &Value) -> bool {
    error["code"] == -32601
        || (error["code"] == -32600
            && error["message"]
                .as_str()
                .is_some_and(|message| message.contains("unknown variant `thread/queue/list`")))
}

impl Codex {
    /// Whether the thread's own configuration trusts its project.
    pub(super) fn trusts_project(&self) -> bool {
        self.trust
            .as_ref()
            .is_some_and(crate::project_trust::CodexTrust::trusts)
    }

    pub(super) fn list_left_queue(&mut self, step: &mut Step) -> Result<(), String> {
        self.call(
            step,
            "thread/queue/list",
            json!({"threadId":self.thread, "limit":64}),
            Pending::LeftQueue,
        )
    }

    /// Takes out of the queue what `result` lists, and resumes the thread once
    /// nothing is left there to run.
    pub(super) fn empty_left_queue(
        &mut self,
        result: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        let left = array(result, "data")?
            .iter()
            .map(|entry| string(entry, "id").map(str::to_owned))
            .collect::<Result<BTreeSet<_>, _>>()?;
        if left.is_empty() {
            return if self.opening.is_some() {
                self.attach(None, step)
            } else {
                self.read_left_goal(step)
            };
        }
        if self.opening.is_some() {
            return self.without_profile(QUEUED, step);
        }
        // Only Codex has a message that isn't among them, or that a deletion
        // didn't take out.
        let held = self.restore.as_mut().map(|restore| &mut restore.held);
        let Some(held) = held.filter(|held| left.is_subset(held)) else {
            return Err("Codex would run a message that was still queued when it stopped, so it was closed again. To let it, close this chat and open it again from its history.".into());
        };
        held.retain(|id| !left.contains(id));
        for id in left {
            self.call(
                step,
                "thread/queue/delete",
                json!({"threadId":self.thread,"queuedSubmissionId":id}),
                Pending::LeftQueueDelete,
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::paused_goal::PausedGoals;
    use super::super::{tests::adapter, *};
    use super::{CodexTrust, Restore, own_profile};

    fn attach_reply(approval: &str, sandbox: &str) -> Value {
        json!({
            "thread": {"id":"thread-exact","canAcceptDirectInput":true,"status":{"type":"idle"}},
            "approvalPolicy": approval,
            "sandbox": {"type":sandbox,"networkAccess":false},
            "approvalsReviewer": "user",
            "model": "model",
            "reasoningEffort": "future-effort",
        })
    }

    fn sent(step: &Step, method: &str) -> Vec<Value> {
        step.writes
            .iter()
            .filter(|frame| frame["method"] == method)
            .cloned()
            .collect()
    }

    /// Connect `adapter` up to its request for the thread, and give that. The
    /// config it reads beside it selects no permission profile.
    fn connect(adapter: &mut Codex) -> Value {
        connect_with(adapter, no_profile())
    }

    /// The reply to a config read that selects no permission profile.
    fn no_profile() -> Value {
        json!({"result":{"config":{},"layers":[]}})
    }

    /// As [`connect`], with the config read answered by `config`.
    fn connect_with(adapter: &mut Codex, config: Value) -> Value {
        let initialize = adapter.initialize().unwrap();
        let mut step = adapter
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":adapter.expected_home.clone()
            }}))
            .unwrap();
        if adapter.restore.is_some() {
            let list = sent(&step, "thread/queue/list");
            step = adapter
                .receive(json!({"id":list[0]["id"],"result":{"data":[],"nextCursor":null}}))
                .unwrap();
            step = no_goal(adapter, &step);
        }
        let step = answer_until_resume(adapter, step, &config).unwrap();
        sent(&step, "thread/resume").remove(0)
    }

    /// Answers that the thread has no goal, once that is asked.
    fn no_goal(adapter: &mut Codex, asked: &Step) -> Step {
        let get = sent(asked, "thread/goal/get").remove(0);
        assert!(sent(asked, "thread/resume").is_empty());
        adapter
            .receive(json!({"id":get["id"],"result":{"goal":null}}))
            .unwrap()
    }

    /// Connect `adapter` to its thread, answering with `reply`, which it takes
    /// as the thread's own settings. Gives the attach request's params and how
    /// the reply was taken.
    fn attach(adapter: &mut Codex, reply: Value) -> (Value, Result<Step, String>) {
        let request = connect(adapter);
        adapter.opening = None;
        let taken = adapter.receive(json!({"id":request["id"],"result":reply}));
        if taken.is_ok() {
            finish_setup(adapter);
        }
        (request["params"].clone(), taken)
    }

    /// Answers the last request of the setup, after which the chat takes input.
    fn finish_setup(adapter: &mut Codex) -> Step {
        assert!(!adapter.ready);
        let skills = adapter
            .pending
            .iter()
            .find_map(|(id, pending)| matches!(pending, Pending::Skills).then(|| id.clone()))
            .unwrap();
        let id: Value = serde_json::from_str(&skills).unwrap();
        let step = adapter
            .receive(json!({"id":id,"result":{"data":[]}}))
            .unwrap();
        assert!(adapter.ready);
        step
    }

    fn attached(approval: &str, sandbox: &str) -> Codex {
        let mut adapter = adapter();
        attach(&mut adapter, attach_reply(approval, sandbox))
            .1
            .unwrap();
        adapter
    }

    fn change(adapter: &mut Codex, mode: &str) -> Value {
        let step = adapter
            .command(Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        step.writes[0]["id"].clone()
    }

    fn updated(adapter: &mut Codex, settings: Value) {
        adapter
            .receive(json!({"method":"thread/settings/updated","params":{
                "threadId":"thread-exact","threadSettings":settings
            }}))
            .unwrap();
    }

    #[test]
    fn a_mode_changed_in_the_chat_is_the_one_asked_for_after_a_crash() {
        let mut adapter = attached("on-request", "readOnly");
        let request = change(&mut adapter, "workspaceWrite");
        assert!(adapter.stopped_continuity().codex_policy().is_none());
        adapter.receive(json!({"id":request,"result":{}})).unwrap();
        // Accepted, but still reported as it was.
        assert!(adapter.stopped_continuity().codex_policy().is_none());
        updated(
            &mut adapter,
            json!({"approvalPolicy":"on-request",
                "sandboxPolicy":{"type":"workspaceWrite","networkAccess":false}}),
        );
        updated(&mut adapter, json!({"serviceTier":"priority"}));
        let policy = adapter.stopped_continuity().codex_policy().unwrap();

        let mut next = super::super::tests::adapter();
        next.trust = Some(CodexTrust {
            projects: json!({"/tmp":{"trust_level":"trusted"}}),
            ..Default::default()
        });
        next.restore = Restore::new(
            policy,
            Some("model".into()),
            Some("future-effort".into()),
            Default::default(),
        );
        let mut reply = attach_reply("on-request", "workspaceWrite");
        reply["serviceTier"] = json!("priority");
        let (params, taken) = attach(&mut next, reply);
        taken.unwrap();
        assert_eq!(params["threadId"], "thread-exact");
        assert_eq!(params["approvalPolicy"], "on-request");
        assert_eq!(params["sandbox"], "workspace-write");
        assert_eq!(params["approvalsReviewer"], "user");
        assert_eq!(params["serviceTier"], "fast");
        assert_eq!(params["model"], "model");
        assert_eq!(params["config"][REASONING_EFFORT_KEY], "future-effort");
        assert_eq!(
            params["config"]["projects"]["/tmp"]["trust_level"],
            "trusted"
        );
        // The account's config may allow more, so nothing is left to it.
        assert_eq!(
            params["config"]["sandbox_workspace_write"],
            json!({"writable_roots":[],"network_access":false,
                "exclude_tmpdir_env_var":false,"exclude_slash_tmp":false})
        );
        assert!(next.stopped_continuity().codex_policy().is_some());

        // Opened with the network and a folder from the account's config, and
        // changed away and back, which Codex answers without the network.
        let workspace = |network: bool| {
            json!({"type":"workspaceWrite","writableRoots":["/srv/shared"],
                "networkAccess":network,"excludeTmpdirEnvVar":true,"excludeSlashTmp":false})
        };
        let opened = |network| {
            let mut reply = attach_reply("on-request", "workspaceWrite");
            reply["sandbox"] = workspace(network);
            reply
        };
        let mut adapter = super::super::tests::adapter();
        attach(&mut adapter, opened(true)).1.unwrap();
        for (mode, sandbox) in [
            ("readOnly", json!({"type":"readOnly","networkAccess":false})),
            ("workspaceWrite", workspace(false)),
        ] {
            let request = change(&mut adapter, mode);
            adapter.receive(json!({"id":request,"result":{}})).unwrap();
            updated(
                &mut adapter,
                json!({"approvalPolicy":"on-request","sandboxPolicy":sandbox}),
            );
        }
        let policy = adapter.stopped_continuity().codex_policy().unwrap();
        let mut next = super::super::tests::adapter();
        next.restore = Restore::new(policy, None, None, Default::default());
        let (params, taken) = attach(&mut next, opened(false));
        taken.unwrap();
        assert_eq!(
            params["config"]["sandbox_workspace_write"],
            json!({"writable_roots":["/srv/shared"],"network_access":false,
                "exclude_tmpdir_env_var":true,"exclude_slash_tmp":false})
        );
    }

    /// Codex reports quick choices one after another, so a crash can come
    /// while it last reported one the person had already left.
    #[test]
    fn a_mode_left_by_a_later_choice_is_never_asked_for_after_a_crash() {
        let known = |adapter: &Codex| {
            adapter
                .stopped_continuity()
                .codex_policy()
                .map(|policy| policy.sandbox["type"].clone())
        };
        let report = |adapter: &mut Codex, approval: &str, sandbox: &str| {
            updated(
                adapter,
                json!({"approvalPolicy":approval,"sandboxPolicy":{"type":sandbox}}),
            );
        };

        // Back to the mode Codex still reports as the first is answered.
        let mut adapter = attached("on-request", "workspaceWrite");
        let wider = change(&mut adapter, "yolo");
        let back = change(&mut adapter, "workspaceWrite");
        adapter.receive(json!({"id":wider,"result":{}})).unwrap();
        assert_eq!(known(&adapter), None);
        report(&mut adapter, "never", "dangerFullAccess");
        assert_eq!(known(&adapter), None);
        adapter.receive(json!({"id":back,"result":{}})).unwrap();
        assert_eq!(known(&adapter), None);
        report(&mut adapter, "on-request", "workspaceWrite");
        assert_eq!(known(&adapter), Some(json!("workspaceWrite")));

        // The first report already is the last choice, with a wider one between.
        // Codex takes them in order, so each is asked for at once.
        for (mode, sandbox) in [
            ("readOnly", "readOnly"),
            ("yolo", "dangerFullAccess"),
            ("readOnly", "readOnly"),
        ] {
            let chosen = adapter
                .command(Command::SetPermissionMode { mode: mode.into() })
                .unwrap();
            let asked = sent(&chosen, "thread/settings/update").remove(0);
            assert_eq!(asked["params"]["sandboxPolicy"]["type"], sandbox);
            adapter
                .receive(json!({"id":asked["id"],"result":{}}))
                .unwrap();
            assert_eq!(known(&adapter), None);
        }
        report(&mut adapter, "on-request", "readOnly");
        assert_eq!(known(&adapter), Some(json!("readOnly")));
        report(&mut adapter, "never", "dangerFullAccess");
        assert_eq!(known(&adapter), None);
        report(&mut adapter, "on-request", "readOnly");
        let policy = adapter.stopped_continuity().codex_policy().unwrap();
        let mut next = super::super::tests::adapter();
        next.restore = Restore::new(policy, None, None, Default::default());
        let mut reply = attach_reply("on-request", "readOnly");
        reply["sandbox"] = json!({"type":"readOnly"});
        let (params, taken) = attach(&mut next, reply);
        taken.unwrap();
        assert_eq!(params["approvalPolicy"], "on-request");
        assert_eq!(params["sandbox"], "read-only");
        assert!(params["config"].get("sandbox_workspace_write").is_none());
    }

    #[test]
    fn a_refused_resume_after_a_crash_names_the_way_on() {
        let policy = attached("on-request", "readOnly")
            .stopped_continuity()
            .codex_policy()
            .unwrap();
        let refuse = |adapter: &mut Codex| {
            let request = connect(adapter);
            let step = adapter
                .receive(json!({"id":request["id"],
                    "error":{"code":-32600,"message":"model not found."}}))
                .unwrap();
            step.events
                .into_iter()
                .find_map(|event| match event {
                    Event::Error {
                        message,
                        fatal: true,
                    } => Some(message),
                    _ => None,
                })
                .unwrap()
        };
        let mut crashed = adapter();
        crashed.restore = Restore::new(policy, Some("gone".into()), None, Default::default());
        assert_eq!(
            refuse(&mut crashed),
            format!(
                "{}model not found. {}",
                chat::CODEX_REFUSED_PREFIX,
                super::OPEN_FROM_HISTORY
            )
        );
        assert_eq!(
            refuse(&mut adapter()),
            format!("{}model not found.", chat::CODEX_REFUSED_PREFIX)
        );
    }

    #[test]
    fn a_thread_reopened_with_other_permissions_is_set_to_its_mode_or_waits_for_one() {
        let policy = || {
            attached("on-request", "readOnly")
                .stopped_continuity()
                .codex_policy()
                .unwrap()
        };
        let mut auto_reviewed = attach_reply("on-request", "readOnly");
        auto_reviewed["approvalsReviewer"] = json!("auto_review");
        let mut networked = attach_reply("on-request", "readOnly");
        networked["sandbox"]["networkAccess"] = json!(true);
        for (reply, set) in [
            (attach_reply("never", "readOnly"), true),
            (attach_reply("on-request", "workspaceWrite"), true),
            (attach_reply("never", "dangerFullAccess"), true),
            // The mode doesn't tell who answers an approval.
            (auto_reviewed, false),
            (networked, true),
        ] {
            let mut next = adapter();
            next.restore = Restore::new(policy(), None, None, Default::default());
            let request = connect(&mut next);
            let step = next
                .receive(json!({"id":request["id"],"result":reply}))
                .unwrap();
            assert!(next.attached && next.unconfirmed.is_some(), "{reply}");
            let updates = sent(&step, "thread/settings/update");
            assert_eq!(updates.len(), usize::from(set), "{reply}");
            let ready = finish_setup(&mut next);
            let list = sent(&ready, "thread/queue/list").remove(0);
            next.receive(json!({"id":list["id"],"result":{"data":[],"nextCursor":null}}))
                .unwrap();
            // It isn't asked for again while the thread has another.
            assert!(next.stopped_continuity().codex_policy().is_none());
            let compacts = |step: &Step| sent(step, "thread/compact/start").len();
            let Some(update) = updates.first() else {
                assert!(next.command(Command::Compact).is_err());
                continue;
            };
            assert_eq!(
                update["params"],
                json!({"threadId":"thread-exact","approvalPolicy":"on-request",
                    "sandboxPolicy":{"type":"readOnly"}})
            );
            let held = next.command(Command::Compact).unwrap();
            assert_eq!(compacts(&held), 0, "{reply}");
            let step = next
                .receive(json!({"id":update["id"],"result":{}}))
                .unwrap();
            assert_eq!(compacts(&step), 1, "{reply}");
        }
        let mut fast = attach_reply("on-request", "readOnly");
        fast["serviceTier"] = json!("priority");
        let mut next = adapter();
        next.restore = Restore::new(policy(), None, None, Default::default());
        let closed = attach(&mut next, fast).1.err().unwrap();
        assert!(closed.ends_with(super::OPEN_FROM_HISTORY) && !next.attached);
        // A tier Codex now names, and which isn't fast, is the same speed.
        let mut standard = attach_reply("on-request", "readOnly");
        standard["serviceTier"] = json!("default");
        let mut next = adapter();
        next.restore = Restore::new(policy(), None, None, Default::default());
        attach(&mut next, standard).1.unwrap();
    }

    /// The project was turned off since the chat had its permissions.
    #[test]
    fn a_thread_reopened_after_a_crash_stays_within_a_project_that_is_off() {
        let policy = attached("never", "dangerFullAccess")
            .stopped_continuity()
            .codex_policy()
            .unwrap();
        let mut networked = attach_reply("on-request", "readOnly");
        networked["sandbox"]["networkAccess"] = json!(true);
        for (reply, same) in [
            (attach_reply("on-request", "readOnly"), true),
            (attach_reply("never", "dangerFullAccess"), false),
            (networked, false),
        ] {
            let mut next = adapter();
            next.trust = Some(CodexTrust {
                projects: json!({"/tmp":{"trust_level":"untrusted"}}),
                limits: [("approvalPolicy", "on-request"), ("sandbox", "read-only")].into(),
                ..Default::default()
            });
            next.restore = Restore::new(policy.clone(), None, None, Default::default());
            let (params, opened) = attach(&mut next, reply.clone());
            assert_eq!(params["approvalPolicy"], "on-request");
            assert_eq!(params["sandbox"], "read-only");
            // Where Codex gives it more, nothing starts before it is set to them.
            let updates = sent(&opened.unwrap(), "thread/settings/update");
            assert_eq!(updates.len(), usize::from(!same), "{reply}");
            assert_eq!(next.unconfirmed.is_none(), same, "{reply}");
            for update in updates {
                assert_eq!(
                    update["params"],
                    json!({"threadId":"thread-exact","approvalPolicy":"on-request",
                        "sandboxPolicy":{"type":"readOnly"}})
                );
            }
        }
    }

    /// What it has to go on with begins before anything could hold it to them.
    #[test]
    fn a_thread_reopened_after_a_crash_only_reads_where_it_goes_on_in_a_project_that_is_off() {
        let policy = attached("never", "dangerFullAccess")
            .stopped_continuity()
            .codex_policy()
            .unwrap();
        for (status, sandbox) in [("active", "readOnly"), ("paused", "dangerFullAccess")] {
            let mut next = adapter();
            next.attached = false;
            next.trust = Some(CodexTrust {
                projects: json!({"/tmp":{"trust_level":"untrusted"}}),
                saved: Some(Default::default()),
                ..Default::default()
            });
            next.restore = Restore::new(policy.clone(), None, None, Default::default());
            let mut asked = Step::default();
            next.attach(None, &mut asked).unwrap();
            let get = sent(&asked, "thread/goal/get").remove(0);
            let goal = json!({"goal":{"status":status}});
            let mut step = next.receive(json!({"id":get["id"],"result":goal})).unwrap();
            if let Some(list) = sent(&step, "thread/queue/list").first() {
                let none = json!({"id":list["id"],"result":{"data":[]}});
                step = next.receive(none).unwrap();
            }
            let resume = sent(&step, "thread/resume").remove(0);
            let (_, named) = SANDBOXES
                .iter()
                .find(|(spelled, _)| resume["params"]["sandbox"] == *spelled)
                .unwrap();
            assert_eq!(*named, sandbox, "{status}");
            let reply = attach_reply("never", sandbox);
            let step = next
                .receive(json!({"id":resume["id"],"result":reply}))
                .unwrap();
            assert!(next.unconfirmed.is_none(), "{status}");
            let says = Event::Item(crate::project_trust::reads_until_chosen());
            assert_eq!(step.events.contains(&says), status == "active");
        }
    }

    /// An adapter for the thread of a crashed server, whose stopped chat
    /// holds `one` and `two`, once it was told that `left` is queued.
    fn restoring(left: &[&str]) -> (Codex, Result<Step, String>) {
        let policy = attached("on-request", "readOnly")
            .stopped_continuity()
            .codex_policy()
            .unwrap();
        let mut next = adapter();
        next.restore = Restore::new(policy, None, None, ["one", "two"].map(str::to_owned).into());
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        assert!(sent(&step, "thread/resume").is_empty());
        let taken = list(&mut next, &step, left);
        (next, taken)
    }

    fn list(adapter: &mut Codex, asked: &Step, left: &[&str]) -> Result<Step, String> {
        let request = sent(asked, "thread/queue/list").remove(0);
        let data: Vec<_> = left.iter().map(|id| json!({"id":id,"input":[]})).collect();
        adapter.receive(json!({"id":request["id"],"result":{"data":data,"nextCursor":null}}))
    }

    #[test]
    fn what_a_crash_left_queued_is_taken_out_before_the_thread_resumes() {
        let (mut next, taken) = restoring(&["one", "two"]);
        let step = taken.unwrap();
        let deletes = sent(&step, "thread/queue/delete");
        assert_eq!(
            deletes
                .iter()
                .map(|delete| delete["params"]["queuedSubmissionId"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
        let first = next
            .receive(json!({"id":deletes[0]["id"],"result":{"deleted":true}}))
            .unwrap();
        assert!(first.writes.is_empty(), "the other is still queued");
        let both = next
            .receive(json!({"id":deletes[1]["id"],"result":{"deleted":true}}))
            .unwrap();
        assert!(sent(&both, "thread/resume").is_empty());
        let empty = list(&mut next, &both, &[]).unwrap();
        let empty = no_goal(&mut next, &empty);
        assert_eq!(sent(&empty, "thread/resume").len(), 1);
    }

    #[test]
    fn a_thread_that_would_run_a_queued_message_is_not_resumed() {
        // One the stopped chat never held, beside one it did.
        assert!(restoring(&["one", "three"]).1.is_err());
        // One that is still there after it was deleted.
        let (mut next, taken) = restoring(&["one"]);
        let delete = sent(&taken.unwrap(), "thread/queue/delete").remove(0);
        let again = next
            .receive(json!({"id":delete["id"],"result":{"deleted":false}}))
            .unwrap();
        assert!(list(&mut next, &again, &["one"]).is_err());
        // One that couldn't be deleted, or a queue that couldn't be read.
        for code in [-32600, -32601] {
            let (mut next, taken) = restoring(&["one"]);
            let delete = sent(&taken.unwrap(), "thread/queue/delete").remove(0);
            let refused = next
                .receive(json!({"id":delete["id"],"error":{"code":code,"message":"No"}}))
                .unwrap();
            assert!(refused.writes.is_empty());
            assert!(
                refused
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { fatal: true, .. }))
            );
        }
    }

    #[test]
    fn a_server_that_keeps_no_queue_resumes_the_thread() {
        let policy = attached("on-request", "readOnly")
            .stopped_continuity()
            .codex_policy()
            .unwrap();
        for (code, message, resumes) in [
            (-32601, "Method not found", 1),
            (
                -32600,
                "Invalid request: unknown variant `thread/queue/list`, expected one of `initialize`",
                1,
            ),
            (-32600, "Invalid request: missing field `threadId`", 0),
            (-32603, "failed to read thread", 0),
        ] {
            let mut next = adapter();
            next.restore = Restore::new(policy.clone(), None, None, Default::default());
            let initialize = next.initialize().unwrap();
            let step = next
                .receive(json!({"id":initialize.writes[0]["id"],"result":{
                    "userAgent":"codex","codexHome":next.expected_home.clone()
                }}))
                .unwrap();
            let request = sent(&step, "thread/queue/list").remove(0);
            let step = next
                .receive(json!({"id":request["id"],"error":{"code":code,"message":message}}))
                .unwrap();
            assert_eq!(sent(&step, "thread/goal/get").len(), resumes, "{message}");
            if resumes == 1 {
                let step = no_goal(&mut next, &step);
                assert_eq!(sent(&step, "thread/resume").len(), 1, "{message}");
            }
        }
    }

    fn goal(status: &str) -> Value {
        json!({"threadId":"thread-exact","objective":"Fix the build","status":status,
            "tokenBudget":null,"createdAt":7})
    }

    const RESTS: &str = "Goal paused: Fix the build. Send /goal resume to go on with it.";

    fn goal_report(adapter: &mut Codex, status: &str) -> Step {
        adapter
            .receive(json!({"method":"thread/goal/updated","params":{
                "threadId":"thread-exact","turnId":null,"goal":goal(status)}}))
            .unwrap()
    }

    fn said(step: &Step) -> Vec<&str> {
        step.events
            .iter()
            .filter_map(|event| match event {
                Event::Item(item) => match &item.content {
                    ItemContent::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                },
                Event::Error { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect()
    }

    /// A new server for the thread of `crashed`, once it was asked for the goal
    /// that one left. Gives that request.
    fn asked_for_the_goal(crashed: &Codex) -> (Codex, Value) {
        let policy = crashed.stopped_continuity().codex_policy().unwrap();
        let mut next = adapter();
        next.restore = Restore::new(policy, None, None, Default::default());
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        let step = list(&mut next, &step, &[]).unwrap();
        assert!(sent(&step, "thread/resume").is_empty());
        let get = sent(&step, "thread/goal/get").remove(0);
        (next, get)
    }

    /// As [`asked_for_the_goal`], with an active one found and paused. Gives
    /// the step that resumes the thread.
    fn resting(crashed: &Codex) -> (Codex, Step) {
        let (mut next, get) = asked_for_the_goal(crashed);
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        assert!(sent(&step, "thread/resume").is_empty());
        let pause = sent(&step, "thread/goal/set").remove(0);
        assert_eq!(
            pause["params"],
            json!({"threadId":"thread-exact","status":"paused","origin":"automatic"})
        );
        let step = next
            .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
            .unwrap();
        assert_eq!(sent(&step, "thread/resume").len(), 1);
        (next, step)
    }

    fn resumed(adapter: &mut Codex, step: &Step, reply: Value) -> Result<Step, String> {
        let request = sent(step, "thread/resume").remove(0);
        adapter.receive(json!({"id":request["id"],"result":reply}))
    }

    #[test]
    fn a_goal_rests_until_the_resumed_thread_was_checked() {
        let crashed = attached("on-request", "readOnly");
        let (mut next, step) = resting(&crashed);
        let taken = resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        assert!(sent(&taken, "thread/goal/set").is_empty());
        // Neither its pause nor a late usage update is a change to tell.
        for status in ["active", "paused"] {
            assert!(said(&goal_report(&mut next, status)).is_empty(), "{status}");
        }
        let step = finish_setup(&mut next);
        let on = sent(&step, "thread/goal/set").remove(0);
        assert_eq!(
            on["params"],
            json!({"threadId":"thread-exact","status":"active","origin":"automatic"})
        );
        next.receive(json!({"id":on["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        assert!(said(&goal_report(&mut next, "paused")).is_empty());
        assert_eq!(
            said(&goal_report(&mut next, "active")),
            ["Goal under way: Fix the build"]
        );
        assert_eq!(
            said(&goal_report(&mut next, "paused")),
            ["Goal paused. Send /goal resume to carry on."]
        );
    }

    #[test]
    fn a_goal_that_was_not_active_is_left_as_it_is() {
        let crashed = attached("on-request", "readOnly");
        for answer in [
            json!({"result":{"goal":null}}),
            json!({"result":{"goal":goal("paused")}}),
            json!({"result":{"goal":goal("blocked")}}),
            // Codex without goals, or with them turned off.
            json!({"error":{"code":-32600,"message":
                "Invalid request: unknown variant `thread/goal/get`, expected one of `initialize`"}}),
            json!({"error":{"code":-32600,"message":"goals feature is disabled"}}),
        ] {
            let (mut next, get) = asked_for_the_goal(&crashed);
            let mut frame = answer.clone();
            frame["id"] = get["id"].clone();
            let step = next.receive(frame).unwrap();
            assert!(sent(&step, "thread/goal/set").is_empty(), "{answer}");
            resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
            let step = finish_setup(&mut next);
            assert!(sent(&step, "thread/goal/set").is_empty(), "{answer}");
        }
    }

    #[test]
    fn a_goal_that_cannot_be_paused_keeps_the_thread_closed() {
        let crashed = attached("on-request", "readOnly");
        let (mut next, get) = asked_for_the_goal(&crashed);
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        let pause = sent(&step, "thread/goal/set").remove(0);
        let refused = next
            .receive(json!({"id":pause["id"],"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        assert!(refused.writes.is_empty());
        assert!(
            refused
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { fatal: true, .. }))
        );
    }

    #[test]
    fn a_resume_that_fails_says_that_the_goal_is_paused() {
        const PAUSED: &str = "Its goal is paused, and goes on once this chat opens again.";
        let crashed = attached("on-request", "readOnly");
        let (mut next, step) = resting(&crashed);
        let mut fast = attach_reply("on-request", "readOnly");
        fast["serviceTier"] = json!("priority");
        let other = resumed(&mut next, &step, fast);
        assert!(other.err().is_some_and(|error| error.ends_with(PAUSED)));

        let (mut next, step) = resting(&crashed);
        let request = sent(&step, "thread/resume").remove(0);
        let refused = next
            .receive(json!({"id":request["id"],"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        assert!(said(&refused)[0].ends_with(PAUSED));

        // Codex takes the thread, but doesn't set the goal going.
        let (mut next, step) = resting(&crashed);
        resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        let on = sent(&finish_setup(&mut next), "thread/goal/set").remove(0);
        let refused = next
            .receive(json!({"id":on["id"],"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        let told = said(&refused);
        assert_eq!(told[0], RESTS);
        assert!(told[1].ends_with("Codex said: no"));
        assert!(!next.goal_goes_on(false));
    }

    #[test]
    fn a_goal_the_person_stopped_stays_paused_after_a_crash() {
        // Codex crashed before it took the pause of the stop.
        let mut crashed = attached("on-request", "readOnly");
        goal_report(&mut crashed, "active");
        let stop = crashed.interrupt_by_reader().unwrap();
        assert_eq!(sent(&stop, "thread/goal/set").len(), 1);
        let (mut next, step) = resting(&crashed);
        resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        assert_eq!(said(&goal_report(&mut next, "paused")), [RESTS]);
        let step = finish_setup(&mut next);
        assert!(sent(&step, "thread/goal/set").is_empty());

        // A stop while the thread is still being taken up.
        let (mut next, step) = resting(&attached("on-request", "readOnly"));
        let stopped = next.interrupt_by_reader().unwrap();
        assert_eq!(said(&stopped), [RESTS]);
        resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        assert!(said(&goal_report(&mut next, "paused")).is_empty());
        let step = finish_setup(&mut next);
        assert!(sent(&step, "thread/goal/set").is_empty());
    }

    /// A server for a thread with an active goal that is still to be given
    /// `mode`, ready for input. Codex opens it in full access.
    fn awaiting(mode: &str) -> (Codex, Step) {
        let mut next = adapter();
        next.await_permission_mode(mode);
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        assert!(sent(&step, "thread/resume").is_empty());
        let get = sent(&step, "thread/goal/get").remove(0);
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        assert!(sent(&step, "thread/resume").is_empty());
        let pause = sent(&step, "thread/goal/set").remove(0);
        assert_eq!(pause["params"]["status"], "paused");
        let step = next
            .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
            .unwrap();
        let (reported, step) = opened_in_full_access(&mut next, step);
        assert!(said(&reported).is_empty());
        (next, step)
    }

    /// Goes on from `step` until the thread is ready for input, with nothing
    /// queued. Gives what came of Codex's report that its goal is paused, and
    /// of the thread being ready.
    fn opened_in_full_access(next: &mut Codex, step: Step) -> (Step, Step) {
        let step = answer_until_resume(next, step, &no_profile()).unwrap();
        // As the thread's own settings.
        next.opening = None;
        let mut reply = attach_reply("never", "dangerFullAccess");
        reply["sandbox"] = json!({"type":"dangerFullAccess"});
        resumed(next, &step, reply).unwrap();
        let reported = goal_report(next, "paused");
        let ready = finish_setup(next);
        let queue = sent(&ready, "thread/queue/list").remove(0);
        next.receive(json!({"id":queue["id"],"result":{"data":[],"nextCursor":null}}))
            .unwrap();
        (reported, ready)
    }

    /// The goal as Codex tells it when it was last changed `at` that time.
    fn goal_changed(status: &str, at: u64) -> Value {
        let mut goal = goal(status);
        goal["updatedAt"] = json!(at);
        json!({ "goal": goal })
    }

    /// A server for a thread whose goal is `left` so, with the notes in
    /// `directory`, once Codex told the goal.
    fn opening_with_notes(directory: &Path, left: Value) -> (Codex, Step) {
        let (mut next, get) = opening_before_goal(directory);
        let step = next.receive(json!({"id":get["id"],"result":left})).unwrap();
        (next, step)
    }

    /// The same, with Codex still to answer what goal the thread has.
    fn opening_before_goal(directory: &Path) -> (Codex, Value) {
        let mut next = adapter();
        next.goals.own_pauses = PausedGoals::new(directory.to_owned());
        next.await_permission_mode("yolo");
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        (next, sent(&step, "thread/goal/get").remove(0))
    }

    /// Opens the thread, and leaves it with its goal paused for that.
    fn left_resting(directory: &Path) -> Codex {
        let (mut chat, step) = opening_with_notes(directory, goal_changed("active", 10));
        let pause = sent(&step, "thread/goal/set").remove(0);
        chat.receive(json!({"id":pause["id"],"result":goal_changed("paused", 20)}))
            .unwrap();
        chat
    }

    /// Whether a chat that finds its goal paused `at` that time sets it going.
    /// Codex takes that.
    fn sets_going(directory: &Path, at: u64) -> bool {
        let (mut chat, step) = opening_with_notes(directory, goal_changed("paused", at));
        assert!(sent(&step, "thread/goal/set").is_empty());
        let (reported, step) = opened_in_full_access(&mut chat, step);
        let sent = sent(&step, "thread/goal/set");
        let Some(on) = sent.first() else {
            assert_eq!(said(&reported), [RESTS]);
            return false;
        };
        assert!(said(&reported).is_empty());
        assert_eq!(on["params"]["status"], "active");
        chat.receive(json!({"id":on["id"],"result":goal_changed("active", at)}))
            .unwrap();
        true
    }

    #[test]
    fn a_goal_whose_chat_closed_before_it_went_on_goes_on_at_the_next_opening() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().canonicalize().unwrap();
        // Nothing says that this pause isn't the person's.
        assert!(!sets_going(&notes, 20));
        left_resting(&notes);
        assert!(sets_going(&notes, 20));
        // Another aim since is someone else's, even in the same second.
        left_resting(&notes);
        let mut edited = goal_changed("paused", 20);
        edited["goal"]["objective"] = json!("Fix the tests");
        let pauses = PausedGoals::new(notes.clone());
        assert!(!pauses.is_ours("thread-exact", &edited["goal"]));
        assert!(pauses.is_ours("thread-exact", &goal_changed("paused", 20)["goal"]));
        assert!(sets_going(&notes, 20));
        // Only once: a pause since is someone else's.
        assert!(!sets_going(&notes, 20));

        // Also where the daemon stopped the chat for an update meanwhile.
        left_resting(&notes).interrupt_for_daemon().unwrap();
        assert!(sets_going(&notes, 20));
    }

    #[test]
    fn a_goal_the_person_paused_stays_paused_at_the_next_opening() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().canonicalize().unwrap();
        // Elsewhere, since the chat closed.
        left_resting(&notes);
        assert!(!sets_going(&notes, 30));

        // By a stop, while it rested.
        let mut chat = left_resting(&notes);
        let stopped = chat.interrupt_by_reader().unwrap();
        assert_eq!(said(&stopped), [RESTS]);
        assert!(!sets_going(&notes, 20));
    }

    /// Opens the thread with its goal `left` so, where `stop` comes before
    /// Codex has told of that goal, and sees that nothing sets it going.
    fn stopped_before_goal(
        directory: &Path,
        left: &str,
        stop: impl FnOnce(&mut Codex) -> Result<Step, String>,
    ) {
        let (mut chat, get) = opening_before_goal(directory);
        stop(&mut chat).unwrap();
        let mut step = chat
            .receive(json!({"id":get["id"],"result":goal_changed(left, 20)}))
            .unwrap();
        let pauses = sent(&step, "thread/goal/set");
        assert_eq!(pauses.len(), usize::from(left == "active"));
        if let Some(pause) = pauses.first() {
            assert_eq!(pause["params"]["status"], "paused");
            step = chat
                .receive(json!({"id":pause["id"],"result":goal_changed("paused", 20)}))
                .unwrap();
        }
        assert_eq!(said(&step), [RESTS]);
        let (_, ready) = opened_in_full_access(&mut chat, step);
        assert!(sent(&ready, "thread/goal/set").is_empty());
    }

    #[test]
    fn a_stop_before_codex_told_of_the_goal_keeps_it_paused() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().canonicalize().unwrap();
        stopped_before_goal(&notes, "active", Codex::interrupt_by_reader);
        assert!(!sets_going(&notes, 20));

        // Also one that an earlier opening left paused.
        left_resting(&notes);
        stopped_before_goal(&notes, "paused", Codex::interrupt_by_reader);
        assert!(!sets_going(&notes, 20));

        // The daemon's own leaves it to the next opening.
        stopped_before_goal(&notes, "active", Codex::interrupt_for_daemon);
        assert!(sets_going(&notes, 20));
    }

    /// A chat that reopens on the Codex server an update kept, where the person
    /// presses Stop at once, up to the thread being there. `running` says
    /// whether one of its goal's turns runs.
    fn stopped_on_a_kept_server(running: bool) -> Codex {
        let mut next = adapter();
        let home = next.expected_home.clone();
        next.retained_identity = Some(ServerIdentity {
            user_agent: "codex".into(),
            canonical_home: home.clone(),
            reported_home: home.to_str().unwrap().into(),
        });
        let request = connect(&mut next);
        next.interrupt_by_reader().unwrap();
        // As the thread's own settings.
        next.opening = None;
        let mut reply = attach_reply("on-request", "workspaceWrite");
        let mut turns = json!([]);
        if running {
            reply["thread"]["status"] = json!({"type":"active","activeFlags":[]});
            turns = json!([{"id":"one","status":"inProgress","items":[]}]);
        }
        reply["initialTurnsPage"] = json!({"data":turns,"nextCursor":null});
        let step = next
            .receive(json!({"id":request["id"],"result":reply}))
            .unwrap();
        assert_eq!(sent(&step, "turn/interrupt").len(), usize::from(running));
        next
    }

    /// The statuses that `step` sets the goal to, and for whom.
    fn sets_goal_to(step: &Step) -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        sent(step, "thread/goal/set")
            .iter()
            .map(|set| {
                (
                    text(&set["params"]["status"]),
                    text(&set["params"]["origin"]),
                )
            })
            .collect()
    }

    #[test]
    fn a_stop_while_a_chat_reopens_on_a_kept_server_pauses_its_goal() {
        let paused = [("paused".to_owned(), "user".to_owned())];
        for running in [true, false] {
            // Codex tells of the goal before the chat is ready, or after.
            let mut next = stopped_on_a_kept_server(running);
            assert!(sets_goal_to(&goal_report(&mut next, "active")).is_empty());
            assert_eq!(sets_goal_to(&finish_setup(&mut next)), paused);

            let mut next = stopped_on_a_kept_server(running);
            assert!(sets_goal_to(&finish_setup(&mut next)).is_empty());
            assert_eq!(sets_goal_to(&goal_report(&mut next, "active")), paused);
            // Only once: whoever sets it going again means it.
            goal_report(&mut next, "paused");
            assert!(sets_goal_to(&goal_report(&mut next, "active")).is_empty());
        }
    }

    #[test]
    fn a_stop_while_a_chat_reopens_ends_nothing_the_person_starts_after_it() {
        let slash = |command: &str| Command::Slash {
            command: command.into(),
        };
        let prompt = Command::Prompt {
            text: "Go on".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };
        // One that starts a tracked run goes another way.
        let mut next = stopped_on_a_kept_server(false);
        finish_setup(&mut next);
        next.command_for_run(crate::model::RunId::new(), prompt.clone())
            .unwrap();
        assert!(sets_goal_to(&goal_report(&mut next, "active")).is_empty());
        for (command, pauses) in [
            (prompt, false),
            (slash("/goal Fix the build"), false),
            (slash("/goal resume"), false),
            // This only asks for the goal.
            (slash("/goal"), true),
        ] {
            let mut next = stopped_on_a_kept_server(false);
            finish_setup(&mut next);
            next.command(command).unwrap();
            let told = sets_goal_to(&goal_report(&mut next, "active"));
            assert_eq!(told.len(), usize::from(pauses));
        }
    }

    #[test]
    fn a_stop_pauses_a_goal_that_codex_did_not_tell_of_or_pause_in_time() {
        let directory = tempfile::tempdir().unwrap();
        let notes = directory.path().canonicalize().unwrap();
        for told in [false, true] {
            let (mut chat, get) = opening_before_goal(&notes);
            chat.interrupt_by_reader().unwrap();
            let step = if told {
                chat.receive(json!({"id":get["id"],"result":goal_changed("active", 20)}))
                    .unwrap();
                // In full access the goal goes on without its pause.
                let at = chat.left_goal_deadline().unwrap();
                chat.give_up_left_goal(at).unwrap()
            } else {
                chat.receive(json!({"id":get["id"],"error":{"code":-32000,"message":"Busy"}}))
                    .unwrap()
            };
            let step = answer_until_resume(&mut chat, step, &no_profile()).unwrap();
            chat.opening = None;
            let mut reply = attach_reply("never", "dangerFullAccess");
            reply["sandbox"] = json!({"type":"dangerFullAccess"});
            resumed(&mut chat, &step, reply).unwrap();
            assert!(sets_goal_to(&finish_setup(&mut chat)).is_empty());
            assert_eq!(
                sets_goal_to(&goal_report(&mut chat, "active")),
                [("paused".to_owned(), "user".to_owned())]
            );
        }
    }

    /// Codex opens the thread in whichever mode the account has it in.
    #[test]
    fn a_chat_says_once_which_mode_it_lost_with_its_account() {
        let opened = |left: Option<&str>, approval: &str, sandbox: &str| {
            let mut next = adapter();
            if let Some(left) = left {
                next.left_permission_mode(left);
            }
            let request = connect(&mut next);
            // As the thread's own settings.
            next.opening = None;
            let mut reply = attach_reply(approval, sandbox);
            reply["sandbox"] = json!({"type":sandbox});
            next.receive(json!({"id":request["id"],"result":reply}))
                .unwrap();
            let step = finish_setup(&mut next);
            assert_eq!(next.mode_left, None, "it is said only once");
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. }))
            );
            said(&step)
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            opened(Some("yolo"), "on-request", "workspaceWrite"),
            [
                "This chat changed accounts, and its permission mode is now Workspace write. Before that it was YOLO. To go back, choose YOLO as its permission mode."
            ]
        );
        assert!(opened(Some("yolo"), "never", "dangerFullAccess").is_empty());
        assert!(opened(None, "on-request", "workspaceWrite").is_empty());
    }

    #[test]
    fn a_goal_goes_on_only_in_the_mode_the_chat_is_to_have() {
        const WAITS: &str = "The goal goes on once this chat has its permission mode.";
        let (mut next, step) = awaiting("readOnly");
        assert!(sent(&step, "thread/goal/set").is_empty());
        assert_eq!(said(&step), [WAITS]);
        // Refused, it is given again later, and the goal waits on.
        let refused = change(&mut next, "readOnly");
        let step = next
            .receive(json!({"id":refused,"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        assert!(sent(&step, "thread/goal/set").is_empty());
        let given = change(&mut next, "readOnly");
        let step = next.receive(json!({"id":given,"result":{}})).unwrap();
        assert!(sent(&step, "thread/goal/set").is_empty());
        let step = next
            .receive(json!({"method":"thread/settings/updated","params":{
                "threadId":"thread-exact","threadSettings":{"approvalPolicy":"on-request",
                    "sandboxPolicy":{"type":"readOnly"}}}}))
            .unwrap();
        assert_eq!(
            sent(&step, "thread/goal/set")[0]["params"]["status"],
            "active"
        );
        // Only once.
        let step = goal_report(&mut next, "active");
        assert_eq!(said(&step), ["Goal under way: Fix the build"]);
        assert!(step.writes.is_empty());

        // The thread opened in it, or the person chose the one it has since.
        let (_, step) = awaiting("yolo");
        assert_eq!(sent(&step, "thread/goal/set").len(), 1);
        assert!(!said(&step).contains(&WAITS));
        let (mut next, _) = awaiting("readOnly");
        let step = next
            .command(Command::SetPermissionMode {
                mode: "yolo".into(),
            })
            .unwrap();
        assert_eq!(sent(&step, "thread/goal/set").len(), 1);
    }

    #[test]
    fn a_goal_stopped_while_it_waits_for_a_mode_stays_paused() {
        let (mut next, _) = awaiting("readOnly");
        let stopped = next.interrupt_by_reader().unwrap();
        assert_eq!(said(&stopped), [RESTS]);
        let given = change(&mut next, "readOnly");
        next.receive(json!({"id":given,"result":{}})).unwrap();
        let step = next
            .receive(json!({"method":"thread/settings/updated","params":{
                "threadId":"thread-exact","threadSettings":{"approvalPolicy":"on-request",
                    "sandboxPolicy":{"type":"readOnly"}}}}))
            .unwrap();
        assert!(sent(&step, "thread/goal/set").is_empty());
    }

    #[test]
    fn a_crashed_goal_waits_for_the_check_and_for_the_mode() {
        let crashed = attached("on-request", "workspaceWrite");
        let policy = crashed.stopped_continuity().codex_policy().unwrap();
        let mut next = adapter();
        next.restore = Restore::new(policy, None, None, Default::default());
        next.await_permission_mode("readOnly");
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        let step = list(&mut next, &step, &[]).unwrap();
        let get = sent(&step, "thread/goal/get").remove(0);
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        let pause = sent(&step, "thread/goal/set").remove(0);
        let step = next
            .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
            .unwrap();
        resumed(
            &mut next,
            &step,
            attach_reply("on-request", "workspaceWrite"),
        )
        .unwrap();
        let step = finish_setup(&mut next);
        assert!(sent(&step, "thread/goal/set").is_empty());
        // The mode needs nothing of the config, which is still being read.
        let given = change(&mut next, "readOnly");
        next.receive(json!({"id":given,"result":{}})).unwrap();
        let step = next
            .receive(json!({"method":"thread/settings/updated","params":{
                "threadId":"thread-exact","threadSettings":{"approvalPolicy":"on-request",
                    "sandboxPolicy":{"type":"readOnly"}}}}))
            .unwrap();
        // Nor has Codex said that nothing in its queue begins a turn, which is
        // waited for only so long.
        assert!(sent(&step, "thread/goal/set").is_empty());
        let at = next.quiet_deadline().expect("it waits only so long");
        let step = next.expire_outcome(at).unwrap();
        assert_eq!(
            sent(&step, "thread/goal/set")[0]["params"]["status"],
            "active"
        );
    }

    /// A chat that is to have `mode`, and what it asks for its goal.
    fn opening_in(mode: &str) -> (Codex, Value) {
        let mut next = adapter();
        next.await_permission_mode(mode);
        let initialize = next.initialize().unwrap();
        let step = next
            .receive(json!({"id":initialize.writes[0]["id"],"result":{
                "userAgent":"codex","codexHome":next.expected_home.clone()
            }}))
            .unwrap();
        let get = sent(&step, "thread/goal/get").remove(0);
        (next, get)
    }

    /// Codex leaves what it was asked last unanswered for as long as it may.
    fn silence(adapter: &mut Codex) -> Step {
        let at = adapter.outcome_deadline().expect("it waits only so long");
        let before = at - std::time::Duration::from_millis(1);
        assert!(adapter.expire_outcome(before).is_none());
        let step = adapter.expire_outcome(at).expect("it is given up");
        assert!(adapter.expire_outcome(at).is_none(), "it is done once");
        step
    }

    fn is_fatal(step: &Step) -> bool {
        step.events
            .iter()
            .any(|event| matches!(event, Event::Error { fatal: true, .. }))
    }

    #[test]
    fn an_opening_goes_on_where_codex_never_tells_its_goal() {
        let (mut next, get) = opening_in("readOnly");
        let step = silence(&mut next);
        assert!(!is_fatal(&step));
        assert!(next.goals.unread);
        // The goal is active, but the thread is on its way.
        let late = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        assert!(late.writes.is_empty());
        let step = answer_until_resume(&mut next, step, &no_profile()).unwrap();
        assert_eq!(sent(&step, "thread/resume").len(), 1);
        assert_eq!(sent(&step, "skills/list").len(), 1);
    }

    #[test]
    fn an_opening_ends_where_codex_never_pauses_a_goal_that_has_to_wait() {
        let (mut next, get) = opening_in("readOnly");
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        let pause = sent(&step, "thread/goal/set").remove(0);
        let given_up = silence(&mut next);
        assert!(given_up.writes.is_empty() && is_fatal(&given_up));
        assert!(said(&given_up)[0].contains("closed again. Try again."));
        let late = next
            .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
            .unwrap();
        assert!(late.writes.is_empty());
    }

    /// In full access the goal needn't wait. Where Codex comes to the pause
    /// after all, that is undone, as nobody chose it.
    #[test]
    fn a_goal_that_codex_pauses_too_late_goes_on_in_full_access() {
        for answered in [false, true] {
            let (mut next, get) = opening_in("yolo");
            let step = next
                .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
                .unwrap();
            let pause = sent(&step, "thread/goal/set").remove(0);
            let step = silence(&mut next);
            assert!(!is_fatal(&step));
            assert_eq!(sent(&step, "skills/list").len(), 1);
            if answered {
                let late = next
                    .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
                    .unwrap();
                assert!(late.writes.is_empty() && said(&late).is_empty());
            }
            let (reported, ready) = opened_in_full_access(&mut next, step);
            assert!(said(&reported).is_empty());
            let on = sent(&ready, "thread/goal/set");
            assert_eq!(on.len(), 1);
            assert_eq!(on[0]["params"]["status"], "active");
        }
    }

    /// Nothing is to begin in a thread that a crash left before that is as it
    /// was, so it isn't opened without the answer, as where Codex refuses.
    #[test]
    fn a_crashed_chat_is_not_reopened_where_codex_never_tells_or_pauses_its_goal() {
        let crashed = attached("on-request", "readOnly");
        let (mut unread, _) = asked_for_the_goal(&crashed);
        let (mut unpaused, get) = asked_for_the_goal(&crashed);
        unpaused
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        for next in [&mut unread, &mut unpaused] {
            let given_up = silence(next);
            assert!(given_up.writes.is_empty() && is_fatal(&given_up));
        }
    }

    #[test]
    fn an_opening_whose_goal_cannot_be_read_goes_on_and_one_not_paused_does_not() {
        let opening = || opening_in("readOnly");
        let (mut next, get) = opening();
        let step = next
            .receive(json!({"id":get["id"],"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        let step = answer_until_resume(&mut next, step, &no_profile()).unwrap();
        assert_eq!(sent(&step, "thread/resume").len(), 1);

        let (mut next, get) = opening();
        let step = next
            .receive(json!({"id":get["id"],"result":{"goal":goal("active")}}))
            .unwrap();
        let pause = sent(&step, "thread/goal/set").remove(0);
        let refused = next
            .receive(json!({"id":pause["id"],"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        assert!(refused.writes.is_empty());
        assert!(said(&refused)[0].contains("closed again. Try again."));
    }

    #[test]
    fn a_goal_ended_by_a_command_codex_never_answered_stays_paused() {
        for (command, stays) in [
            ("/goal pause", true),
            ("/goal clear", true),
            ("/goal", false),
        ] {
            let mut crashed = attached("on-request", "readOnly");
            goal_report(&mut crashed, "active");
            crashed
                .command(Command::Slash {
                    command: command.into(),
                })
                .unwrap();
            let (mut next, step) = resting(&crashed);
            resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
            goal_report(&mut next, "paused");
            let step = finish_setup(&mut next);
            assert_eq!(
                sent(&step, "thread/goal/set").is_empty(),
                stays,
                "{command}"
            );
        }
        // A stop counts after it was given up, until the goal is set going.
        let mut crashed = attached("on-request", "readOnly");
        goal_report(&mut crashed, "active");
        crashed.interrupt_by_reader().unwrap();
        let given_up = crashed.outcome_deadline().unwrap();
        crashed.expire_outcome(given_up).unwrap();
        assert!(!crashed.stop_unconfirmed());
        let (mut next, step) = resting(&crashed);
        resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        let step = finish_setup(&mut next);
        assert!(sent(&step, "thread/goal/set").is_empty());
        crashed
            .command(Command::Slash {
                command: "/goal resume".into(),
            })
            .unwrap();
        assert!(!crashed.goal_stop_unanswered());

        // One Codex answered no longer counts.
        let mut crashed = attached("on-request", "readOnly");
        goal_report(&mut crashed, "active");
        let stop = crashed.interrupt_by_reader().unwrap();
        let pause = sent(&stop, "thread/goal/set").remove(0);
        assert!(crashed.goal_stop_unanswered());
        crashed
            .receive(json!({"id":pause["id"],"result":{"goal":goal("paused")}}))
            .unwrap();
        assert!(!crashed.goal_stop_unanswered());
    }

    #[test]
    fn a_goal_someone_else_gave_meanwhile_is_not_set_going() {
        let (mut next, step) = resting(&attached("on-request", "readOnly"));
        resumed(&mut next, &step, attach_reply("on-request", "readOnly")).unwrap();
        let mut other = goal("paused");
        other["objective"] = json!("Write the docs");
        other["createdAt"] = json!(8);
        let step = next
            .receive(json!({"method":"thread/goal/updated","params":{
                "threadId":"thread-exact","turnId":null,"goal":other}}))
            .unwrap();
        assert!(said(&step)[0].starts_with("Goal paused: Write the docs"));
        let step = finish_setup(&mut next);
        assert!(sent(&step, "thread/goal/set").is_empty());
    }

    #[test]
    fn a_mode_change_codex_never_settled_leaves_the_policy_unknown() {
        // Chosen away and back: the first reply says nothing of the second.
        let mut adapter = attached("on-request", "readOnly");
        let away = change(&mut adapter, "yolo");
        let back = change(&mut adapter, "readOnly");
        adapter.receive(json!({"id":away,"result":{}})).unwrap();
        assert!(adapter.stopped_continuity().codex_policy().is_none());
        updated(
            &mut adapter,
            json!({"approvalPolicy":"never","sandboxPolicy":{"type":"dangerFullAccess"}}),
        );
        assert!(adapter.stopped_continuity().codex_policy().is_none());
        updated(
            &mut adapter,
            json!({"approvalPolicy":"on-request","sandboxPolicy":{"type":"readOnly"}}),
        );
        adapter.receive(json!({"id":back,"result":{}})).unwrap();
        assert!(adapter.stopped_continuity().codex_policy().is_some());
        // Refused by Codex, or by a server that crashed as it answered.
        let refused = change(&mut adapter, "yolo");
        adapter
            .receive(json!({"id":refused,"error":{"code":-32600,"message":"no"}}))
            .unwrap();
        assert!(adapter.stopped_continuity().codex_policy().is_none());
    }

    /// Codex keeps the paths a person's own profile denied after a change of
    /// mode, and then names no profile.
    #[test]
    fn a_custom_profile_is_still_one_after_a_mode_change() {
        let mut reply = attach_reply("on-request", "readOnly");
        reply["activePermissionProfile"] = json!({"id":"mine","extends":null});
        let choose = |adapter: &mut Codex, mode: &str, sandbox: &str| {
            let request = change(adapter, mode);
            adapter.receive(json!({"id":request,"result":{}})).unwrap();
            updated(
                adapter,
                json!({"approvalPolicy":"on-request","sandboxPolicy":{"type":sandbox},
                    "activePermissionProfile":null}),
            );
        };
        let mut adapter = adapter();
        attach(&mut adapter, reply).1.unwrap();
        for (mode, sandbox) in [
            ("workspaceWrite", "workspaceWrite"),
            ("readOnly", "readOnly"),
        ] {
            choose(&mut adapter, mode, sandbox);
            assert!(adapter.stopped_continuity().codex_policy().is_none());
        }

        // One taken up while the chat runs, and left again.
        let mut adapter = attached("on-request", "readOnly");
        updated(
            &mut adapter,
            json!({"activePermissionProfile":{"id":"mine","extends":":read-only"}}),
        );
        choose(&mut adapter, "workspaceWrite", "workspaceWrite");
        assert!(adapter.stopped_continuity().codex_policy().is_none());

        // The same changes without such a profile can be asked for again.
        let mut adapter = attached("on-request", "readOnly");
        choose(&mut adapter, "workspaceWrite", "workspaceWrite");
        assert!(adapter.stopped_continuity().codex_policy().is_some());
    }

    /// A thread opened again after its mode was changed names no profile, so
    /// only the config can still tell of one.
    #[test]
    fn a_config_that_may_select_a_custom_profile_leaves_the_policy_unknown() {
        for (config, known) in [
            (json!({"result":{"config":{}}}), true),
            (
                json!({"result":{"config":{"default_permissions":null}}}),
                true,
            ),
            (
                json!({"result":{"config":{"default_permissions":":workspace"}}}),
                true,
            ),
            (
                json!({"result":{"config":{"default_permissions":"mine"}}}),
                false,
            ),
        ] {
            let mut adapter = adapter();
            let request = connect_with(&mut adapter, config.clone());
            let mut reply = attach_reply("on-request", "readOnly");
            if let Some(id) = request["params"]["permissions"].as_str() {
                reply["activePermissionProfile"] = json!({ "id": id });
            }
            adapter
                .receive(json!({"id":request["id"],"result":reply}))
                .unwrap();
            assert_eq!(
                adapter.stopped_continuity().codex_policy().is_some(),
                known,
                "{config}"
            );
        }

        // Of a project only the thread trusts, the read leaves out the profile.
        let project = |id: &str| {
            json!({"config":{"default_permissions":":workspace"},"layers":[
                {"name":{"type":"sessionFlags"},"config":{"model":"model"}},
                {"name":{"type":"project"},"disabledReason":"not trusted",
                    "config":{"default_permissions":id}},
                {"name":{"type":"user"},"config":{"default_permissions":":workspace"}},
            ]})
        };
        assert_eq!(own_profile(&project("mine"), true), Ok(Some("mine")));
        assert_eq!(own_profile(&project("mine"), false), Ok(None));
        assert_eq!(own_profile(&project(":read-only"), true), Ok(None));
        assert!(own_profile(&json!({"config":{}}), true).is_err());
        let mut adapter = adapter();
        for (level, trusts) in [("untrusted", false), ("trusted", true)] {
            adapter.trust = Some(CodexTrust {
                projects: json!({"/work":{"trust_level":level}}),
                ..Default::default()
            });
            assert_eq!(adapter.trusts_project(), trusts);
            let mut step = Step::default();
            adapter.attach_thread(&mut step).unwrap();
            assert_eq!(
                sent(&step, "config/read")[0]["params"]["includeLayers"],
                trusts
            );
        }

        // Not answered yet.
        let mut adapter = attached("on-request", "readOnly");
        adapter.attach_thread(&mut Step::default()).unwrap();
        assert!(adapter.stopped_continuity().codex_policy().is_none());
    }

    #[test]
    fn a_subagent_may_have_no_more_than_the_mode_chosen_last() {
        let named = |adapter: &Codex| {
            let mut params = json!({});
            let limit = adapter.confirmed_policy.limit().unwrap();
            limit.name_in(&mut params);
            json!([params["approvalPolicy"], params["sandbox"]])
        };
        // One chosen while Codex has yet to answer for another isn't sent yet.
        let choose = |adapter: &mut Codex, mode: &str| {
            let mode = mode.into();
            adapter
                .command(Command::SetPermissionMode { mode })
                .unwrap()
        };
        let mut adapter = attached("on-request", "workspaceWrite");
        assert_eq!(named(&adapter), json!(["on-request", "workspace-write"]));
        // More counts once Codex reports it, and less from the start.
        change(&mut adapter, "yolo");
        assert_eq!(named(&adapter), json!(["on-request", "workspace-write"]));
        choose(&mut adapter, "readOnly");
        assert_eq!(named(&adapter), json!(["on-request", "read-only"]));
        let full = json!({"approvalPolicy":"never","sandboxPolicy":{"type":"dangerFullAccess"}});
        updated(&mut adapter, full.clone());
        assert_eq!(named(&adapter), json!(["on-request", "read-only"]));
        choose(&mut adapter, "yolo");
        updated(&mut adapter, full);
        assert_eq!(named(&adapter), json!(["never", "danger-full-access"]));
    }

    #[test]
    fn a_policy_a_request_cannot_spell_is_not_restored() {
        assert!(
            attached("never", "externalSandbox")
                .stopped_continuity()
                .codex_policy()
                .is_none()
        );
        for (profile, known) in [(":workspace", true), ("mine", false)] {
            let mut reply = attach_reply("on-request", "readOnly");
            reply["activePermissionProfile"] = json!({"id":profile,"extends":null});
            let mut adapter = adapter();
            attach(&mut adapter, reply).1.unwrap();
            assert_eq!(
                adapter.stopped_continuity().codex_policy().is_some(),
                known,
                "{profile}"
            );
        }
    }
}
