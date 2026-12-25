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
use super::{Codex, Pending, SANDBOXES, Step, Value, array, json, string};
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
        }
    }

    /// Whether a person defined the profile in use.
    fn custom(&self) -> bool {
        !self.profile.is_null() && !built_in(&self.profile["id"])
    }

    /// The sandbox as a request spells it, when asking for this policy again
    /// can restore all of it.
    fn requested_sandbox(&self) -> Option<&'static str> {
        if self.custom() || self.approval.is_null() {
            return None;
        }
        let kind = self.sandbox["type"].as_str()?;
        SANDBOXES
            .iter()
            .find_map(|(spelled, name)| (*name == kind).then_some(*spelled))
    }

    /// What `workspace-write` allows beyond its name, as Codex's config spells
    /// it. The account's config can allow more than this thread had, so what
    /// it had none of is written out too.
    fn workspace_access(&self) -> Option<Value> {
        let sandbox = &self.sandbox;
        (sandbox["type"] == "workspaceWrite").then(|| {
            json!({
                "writable_roots": sandbox["writableRoots"].as_array().cloned().unwrap_or_default(),
                "network_access": sandbox["networkAccess"] == true,
                "exclude_tmpdir_env_var": sandbox["excludeTmpdirEnvVar"] == true,
                "exclude_slash_tmp": sandbox["excludeSlashTmp"] == true,
            })
        })
    }

    fn fast(&self) -> bool {
        // Asked for as `fast`, and reported as `priority` by later versions.
        matches!(self.tier.as_str(), Some("fast" | "priority"))
    }

    /// Whether a server that was asked for this policy took it up.
    fn restored(&self, reply: &Self) -> bool {
        let reviewer = self.reviewer == reply.reviewer
            || (self.reviewer.is_null() && reply.reviewer == "user");
        self.approval == reply.approval
            && self.sandbox == reply.sandbox
            && reviewer
            && (self.fast() || !reply.fast())
    }
}

/// Whether `id` names a permission profile of Codex's own.
fn built_in(id: &Value) -> bool {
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
    /// The config is known to select no profile a person defined. A thread
    /// whose mode was changed before it was opened here can have one that only
    /// the config still shows.
    config_built_in: bool,
}

impl ConfirmedPolicy {
    pub(super) fn attached(&mut self, reply: &Value) {
        let policy = ThreadPolicy::attached(reply);
        *self = Self {
            // The same thread, attached to again, keeps what it denies.
            custom: self.custom || policy.custom(),
            policy: Some(policy),
            chosen: None,
            unconfirmed: false,
            // Read beside the attach, it can be answered first.
            config_built_in: self.config_built_in,
        };
    }

    /// The config is about to be read, so what an earlier one said is over.
    pub(super) fn config_asked(&mut self) {
        self.config_built_in = false;
    }

    /// Take the result of a `config/read`, as [`own_profile`] does.
    pub(super) fn config_read(&mut self, read: &Value, trusts_project: bool) {
        self.config_built_in = own_profile(read, trusts_project) == Ok(None);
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
        if self.as_chosen() {
            self.unconfirmed = false;
        }
    }

    /// Codex accepted the latest change asked for. It sends no update when the
    /// thread was already there, so that alone also confirms it. A sandbox
    /// with more than its name gives is still to be reset by an update.
    pub(super) fn accepted(&mut self) {
        let Some(policy) = &self.policy else {
            return;
        };
        let bare = policy.sandbox["networkAccess"] != true
            && policy.sandbox["writableRoots"]
                .as_array()
                .is_none_or(Vec::is_empty);
        if bare && self.as_chosen() {
            self.unconfirmed = false;
        }
    }

    /// The policy to ask the next server for, when it is known and asking can
    /// restore it.
    pub(super) fn stopped(&self) -> Option<ThreadPolicy> {
        self.policy
            .as_ref()
            .filter(|policy| {
                !self.unconfirmed
                    && !self.custom
                    && self.config_built_in
                    && self.as_chosen()
                    && policy.requested_sandbox().is_some()
            })
            .cloned()
    }
}

/// How a chat whose server crashed takes up its thread again.
pub(super) struct Restore {
    policy: ThreadPolicy,
    sandbox: &'static str,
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
            sandbox: policy.requested_sandbox()?,
            policy,
            model,
            reasoning,
            held,
        })
    }

    pub(super) fn request(&self, params: &mut Value) {
        params["approvalPolicy"] = self.policy.approval.clone();
        params["sandbox"] = json!(self.sandbox);
        params["serviceTier"] = json!(self.policy.fast().then_some("fast"));
        if self.policy.reviewer.is_string() {
            params["approvalsReviewer"] = self.policy.reviewer.clone();
        }
        if let Some(model) = &self.model {
            params["model"] = json!(model);
        }
        if let Some(reasoning) = &self.reasoning {
            params["config"][super::REASONING_EFFORT_KEY] = json!(reasoning);
        }
        if let Some(access) = self.policy.workspace_access() {
            params["config"]["sandbox_workspace_write"] = access;
        }
    }

    pub(super) fn check(&self, reply: &Value) -> Result<(), String> {
        if self.policy.restored(&ThreadPolicy::attached(reply)) {
            Ok(())
        } else {
            Err(format!(
                "Codex reopened this conversation with different permissions or speed, so it was closed again. No message was sent to it. {OPEN_FROM_HISTORY}"
            ))
        }
    }
}

/// Trying again asks for the same, so this is the way on when Codex won't
/// give it. Its history opens the thread as Codex saved it.
const OPEN_FROM_HISTORY: &str = "To go on without its last model and speed, close this chat and open it again from its history. It may then open with other permissions.";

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
        self.projects
            .as_ref()
            .and_then(Value::as_object)
            .is_some_and(|projects| {
                projects
                    .values()
                    .any(|project| project["trust_level"] == "trusted")
            })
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
            return self.attach_thread(step);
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
    use super::super::{tests::adapter, *};
    use super::{Restore, own_profile};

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
        connect_with(adapter, json!({"result":{"config":{},"layers":[]}}))
    }

    /// As [`connect`], with the config read answered by `config`.
    fn connect_with(adapter: &mut Codex, mut config: Value) -> Value {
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
        }
        config["id"] = sent(&step, "config/read").remove(0)["id"].clone();
        adapter.receive(config).unwrap();
        sent(&step, "thread/resume").remove(0)
    }

    /// Connect `adapter` to its thread, answering with `reply`. Gives the
    /// attach request's params and how the reply was taken.
    fn attach(adapter: &mut Codex, reply: Value) -> (Value, Result<Step, String>) {
        let request = connect(adapter);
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
        next.projects = Some(json!({"/tmp":{"trust_level":"trusted"}}));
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
        for mode in ["readOnly", "yolo", "readOnly"] {
            let request = change(&mut adapter, mode);
            adapter.receive(json!({"id":request,"result":{}})).unwrap();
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
    fn an_ordinary_resume_still_leaves_the_thread_its_own_settings() {
        let mut adapter = adapter();
        let (params, taken) = attach(&mut adapter, attach_reply("never", "dangerFullAccess"));
        taken.unwrap();
        for setting in ["approvalPolicy", "sandbox", "serviceTier", "model"] {
            assert!(params.get(setting).is_none(), "{setting}");
        }
    }

    #[test]
    fn a_thread_reopened_with_other_permissions_closes_before_any_input() {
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
        let mut fast = attach_reply("on-request", "readOnly");
        fast["serviceTier"] = json!("priority");
        for reply in [
            attach_reply("never", "readOnly"),
            attach_reply("on-request", "workspaceWrite"),
            attach_reply("never", "dangerFullAccess"),
            auto_reviewed,
            networked,
            fast,
        ] {
            let mut next = adapter();
            next.restore = Restore::new(policy(), None, None, Default::default());
            let (_, taken) = attach(&mut next, reply.clone());
            assert!(
                taken
                    .err()
                    .is_some_and(|error| error.ends_with(super::OPEN_FROM_HISTORY)),
                "{reply}"
            );
            assert!(!next.attached);
        }
        // A tier Codex now names, and which isn't fast, is the same speed.
        let mut standard = attach_reply("on-request", "readOnly");
        standard["serviceTier"] = json!("default");
        let mut next = adapter();
        next.restore = Restore::new(policy(), None, None, Default::default());
        attach(&mut next, standard).1.unwrap();
    }

    /// An adapter for the thread of a crashed server, whose stopped chat
    /// holds `one`
    /// and `two`, once it was told that `left` is queued.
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
            assert_eq!(sent(&step, "thread/resume").len(), resumes, "{message}");
        }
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
            (
                json!({"result":{"config":{"default_permissions":7}}}),
                false,
            ),
            (json!({"result":{}}), false),
            (
                json!({"error":{"code":-32603,"message":"failed to read config"}}),
                false,
            ),
        ] {
            let mut adapter = adapter();
            let request = connect_with(&mut adapter, config.clone());
            adapter
                .receive(
                    json!({"id":request["id"],"result":attach_reply("on-request", "readOnly")}),
                )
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
            adapter.projects = Some(json!({"/work":{"trust_level":level}}));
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
