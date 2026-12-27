//! The approval policy `on-failure`, with which newer versions of Codex
//! neither start nor resume a thread. A chat that was to have it asks again
//! with `on-request`: both run a command in the sandbox without asking and ask
//! before leaving it. With `on-request` alone Codex can have its own reviewer
//! answer, so the person is named as who does: the chat gets no more than it was
//! to have. A Codex that still takes `on-failure` is asked only once, and keeps
//! it.
use super::*;
use crate::agent::Provider;

const ON_FAILURE: &str = "on-failure";
const ON_REQUEST: &str = "on-request";

/// Whether `error` refuses a thread because Codex has no `on-failure`. Where a
/// configuration file names that, the file is to be corrected instead.
pub(super) fn is_refused(error: &Value) -> bool {
    error["message"].as_str().is_some_and(|message| {
        message.contains("unknown variant `on-failure`")
            && !crate::project_trust::CodexFallback::applies_to(message)
    })
}

/// The mode that takes the place of `mode` where that has `on-failure`.
fn instead_of(mode: &str) -> Option<String> {
    let (approval, sandbox) = permission_settings(mode)?;
    if approval != ON_FAILURE {
        return None;
    }
    permission_mode(&json!(ON_REQUEST), &json!({"type":sandbox}))
}

/// Puts `on-request` in the place of `on-failure` in `approval`, with the person
/// as the `reviewer`, as nobody else ever answers under `on-failure`. Gives
/// whether it was there.
pub(super) fn leave(approval: &mut Value, reviewer: &mut Value) -> bool {
    let left = *approval == ON_FAILURE;
    if left {
        *approval = json!(ON_REQUEST);
        *reviewer = json!("user");
    }
    left
}

impl Codex {
    /// Has the thread that Codex [refused](is_refused) asked for with
    /// `on-request`, which the chat says once that is there. Gives whether it
    /// was asked for with `on-failure`, so that this is done once at most.
    pub(super) fn leave_on_failure(&mut self) -> bool {
        let mut left = None;
        if self.start["approvalPolicy"] == ON_FAILURE {
            let mut reviewer = Value::Null;
            leave(&mut self.start["approvalPolicy"], &mut reviewer);
            self.start["approvalsReviewer"] = reviewer;
            left = Some(match self.start["sandbox"].as_str() {
                Some(sandbox) => format!("{ON_FAILURE}/{sandbox}"),
                None => ON_FAILURE.to_owned(),
            });
        }
        // A thread that goes on is asked for with these.
        let restored = self.restore.as_mut().map(|restore| &mut restore.settings);
        for settings in restored.into_iter().chain(self.opening.as_mut()) {
            left = settings.leave_on_failure().or(left);
        }
        let Some(left) = left else {
            return false;
        };
        // What was still to be set once the thread is there.
        if let Some(switch) = &mut self.switch
            && let Some(mode) = instead_of(switch.mode())
        {
            switch.goes_to(mode);
        }
        for mode in [&mut self.awaited_mode, &mut self.launch_counts] {
            if let Some(instead) = mode.as_deref().and_then(instead_of) {
                *mode = Some(instead);
            }
        }
        let now = instead_of(&left);
        let [left, now] = [left.as_str(), now.as_deref().unwrap_or(ON_REQUEST)]
            .map(|mode| chat::permission_mode::spec_label(Provider::Codex, mode));
        let notice = settings_notice(format!(
            "This version of Codex no longer has the permission mode “{left}”. This chat uses “{now}” instead, which allows no more."
        ));
        if let Event::Item(notice) = notice {
            self.project_notices.push(notice);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_execution::permission::allows_no_more;

    /// What Codex 0.172 answers `thread/start` with.
    const REFUSAL: &str = "unknown variant `on-failure`, expected one of `untrusted`, `on-request`, `granular`, `never`";

    /// A chat that starts its thread with `arguments`, and that request.
    fn starts(home: &Path, arguments: &[&str]) -> (Box<dyn Adapter>, Value) {
        let launch = Launch {
            provider: Provider::Codex,
            session_id: None,
            recipe: crate::model::LaunchRecipe {
                unset_environment: Default::default(),
                program: "codex".into(),
                arguments: arguments.iter().map(|&argument| argument.into()).collect(),
                working_directory: home.into(),
                environment: [("CODEX_HOME".into(), home.to_str().unwrap().into())].into(),
            },
            draft_model: None,
        };
        let (_, mut codex) =
            create_with_listener_for_start(&launch, home.join("own.sock")).unwrap();
        let hello = codex.initialize().unwrap();
        let server = json!({"userAgent":"codex","codexHome":home});
        let step = codex
            .receive(json!({"id":hello.writes[0]["id"],"result":server}))
            .unwrap();
        let start = started(&step).unwrap();
        (codex, start)
    }

    fn started(step: &Step) -> Option<Value> {
        let mut sent = step.writes.iter();
        sent.find(|frame| frame["method"] == "thread/start")
            .cloned()
    }

    fn refuse(codex: &mut dyn Adapter, start: &Value, message: &str) -> Step {
        let error = json!({"code":-32600,"message":message});
        codex
            .receive(json!({"id":start["id"],"error":error}))
            .unwrap()
    }

    /// Codex starts the thread as `start` asks for it.
    fn take(codex: &mut dyn Adapter, start: &Value, sandbox: &str) -> Step {
        let result = json!({
            "thread":{"id":"thread","status":{"type":"idle"},"canAcceptDirectInput":true},
            "approvalPolicy":start["params"]["approvalPolicy"],
            "sandbox":{"type":sandbox},
        });
        codex
            .receive(json!({"id":start["id"],"result":result}))
            .unwrap()
    }

    fn notices(step: &Step) -> Vec<&str> {
        let texts = step.events.iter().filter_map(|event| match event {
            Event::Item(Item {
                role: Role::System,
                content: ItemContent::Text { text, .. },
                ..
            }) => Some(text.as_str()),
            _ => None,
        });
        texts.collect()
    }

    fn is_fatal(step: &Step) -> bool {
        let mut events = step.events.iter();
        events.any(|event| matches!(event, Event::Error { fatal: true, .. }))
    }

    #[test]
    fn a_chat_codex_refuses_on_failure_starts_with_on_request_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        for (sandbox, kind, mode, left, now) in [
            (
                "read-only",
                "readOnly",
                "readOnly",
                "Read only, ask on failure",
                "“Read only”",
            ),
            (
                "workspace-write",
                "workspaceWrite",
                "workspaceWrite",
                "Workspace write, ask on failure",
                "“Workspace write”",
            ),
            (
                "danger-full-access",
                "dangerFullAccess",
                "on-request/danger-full-access",
                "Full access, ask on failure",
                "“Full access”",
            ),
        ] {
            let asked = format!("on-failure/{sandbox}");
            let arguments = ["--ask-for-approval", ON_FAILURE, "--sandbox", sandbox];
            let (mut codex, first) = starts(&home, &arguments);
            assert_eq!(first["params"]["approvalPolicy"], ON_FAILURE);

            let step = refuse(codex.as_mut(), &first, REFUSAL);
            assert!(!is_fatal(&step), "{asked}");
            assert!(notices(&step).is_empty(), "it hasn't started yet");
            let second = started(&step).unwrap();
            assert_eq!(second["params"]["approvalPolicy"], ON_REQUEST);
            // The account's configuration can name Codex's own reviewer.
            assert_eq!(second["params"]["approvalsReviewer"], "user");
            // Nothing else about the thread changes.
            let mut same = second["params"].clone();
            same["approvalPolicy"] = json!(ON_FAILURE);
            same.as_object_mut().unwrap().remove("approvalsReviewer");
            assert_eq!(same, first["params"]);

            let step = take(codex.as_mut(), &second, kind);
            assert!(
                step.events
                    .contains(&Event::PermissionMode(Some(mode.into())))
            );
            let said = notices(&step);
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(said[0].contains(left) && said[0].contains(now), "{said:?}");
            // It never gets more than it was started with.
            assert!(allows_no_more(Provider::Codex, &asked, mode), "{asked}");
        }
    }

    #[test]
    fn a_policy_named_alone_leaves_the_sandbox_to_codex() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let (mut codex, first) = starts(&home, &["--ask-for-approval", ON_FAILURE]);
        let step = refuse(codex.as_mut(), &first, REFUSAL);
        let second = started(&step).unwrap();
        assert_eq!(second["params"]["approvalPolicy"], ON_REQUEST);
        assert!(second["params"]["sandbox"].is_null());
        let step = take(codex.as_mut(), &second, "readOnly");
        let said = notices(&step).join("\n");
        assert!(said.contains("“Ask on failure”"), "{said}");
        assert!(said.contains("“Ask when the agent requests it”"), "{said}");
    }

    #[test]
    fn a_codex_that_takes_on_failure_keeps_it() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        let mode = "on-failure/workspace-write";
        let arguments = ["-a", ON_FAILURE, "-s", "workspace-write"];
        let (mut codex, start) = starts(&home, &arguments);
        let step = take(codex.as_mut(), &start, "workspaceWrite");
        assert!(
            step.events
                .contains(&Event::PermissionMode(Some(mode.into())))
        );
        assert!(started(&step).is_none() && notices(&step).is_empty());
    }

    #[test]
    fn another_refusal_ends_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        // Twice the same is asked again once.
        let (mut codex, first) = starts(&home, &["-a", ON_FAILURE, "-s", "read-only"]);
        let step = refuse(codex.as_mut(), &first, REFUSAL);
        let second = started(&step).unwrap();
        let step = refuse(codex.as_mut(), &second, REFUSAL);
        assert!(is_fatal(&step) && started(&step).is_none());

        let in_file = "failed to load configuration: /home/person/.codex/config.toml:1:19: unknown variant `on-failure`, expected one of `untrusted`, `on-request`";
        for (approval, refusal) in [
            (ON_FAILURE, "no such thread"),
            (ON_FAILURE, in_file),
            ("never", REFUSAL),
            ("untrusted", "Invalid request: unknown variant `untrusted`"),
        ] {
            let (mut codex, start) = starts(&home, &["-a", approval, "-s", "read-only"]);
            let step = refuse(codex.as_mut(), &start, refusal);
            assert!(is_fatal(&step), "{approval}: {refusal}");
            assert!(started(&step).is_none(), "{approval}: {refusal}");
        }
    }
}
