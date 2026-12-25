//! What a caller may answer of what an agent asks. Listing the requests and
//! answering one both decide by [`Answers::allowed`], so a caller is offered
//! what would be accepted from it.
use super::{
    Answerer, Authority, Run, SharedHost, State, answer_grants, answer_outlasts_chat,
    caller_ceiling, chat, registry,
};
use crate::{agent::Provider, agent_execution::permission::Ceiling};

const ASK_AGAIN: &str = "send the child a new message that asks for the work again";

/// How a lead asks again for the work of a child whose `run` has ended.
fn ask_again(run: &Run) -> String {
    match run.state {
        // A plain message is refused until its owner acknowledges this.
        State::Interrupted => format!(
            "inspect its conversation and ask for the work again with `cagents agent send {} --acknowledge-interrupted {} PROMPT`",
            run.agent, run.id
        ),
        _ => ASK_AGAIN.into(),
    }
}

/// Whether a caller may give one answer, and otherwise why not.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Allowed {
    Yes,
    /// Only if it turns the request down, as the provider's adapter reads it.
    IfRefusing(String),
    No(String),
}

/// What holds a caller back from answering an agent.
pub(super) struct Answers {
    provider: Provider,
    /// The caller isn't a person, and one has taken the agent over.
    taken_over: bool,
    /// The caller isn't a person, and the agent's run has ended: how it asks
    /// for the work again.
    ended: Option<String>,
    ceiling: Option<Ceiling>,
}

impl Answers {
    pub fn of(
        host: &SharedHost,
        authority: &Authority,
        provider: Provider,
        run: &Run,
    ) -> Result<Self, String> {
        let person = Answerer::of(host, authority)?.person;
        let ceiling = caller_ceiling(host, authority)?;
        let taken_over = !person
            && registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_is_interactive(run.agent)?;
        Ok(Self {
            provider,
            taken_over,
            ended: (!person && run.state.is_terminal()).then(|| ask_again(run)),
            ceiling,
        })
    }

    /// For a caller whose standing couldn't be read: only refusals, the least
    /// an agent's owner is held to while it has the agent. Answering reads
    /// the standing again.
    pub fn least(provider: Provider) -> Self {
        Self {
            provider,
            taken_over: false,
            ended: Some(ASK_AGAIN.into()),
            ceiling: Some(Ceiling::unknown()),
        }
    }

    /// Whether the caller may answer `request` with `action`.
    pub fn allowed(&self, request: &chat::Request, action: &str) -> Allowed {
        if self.taken_over {
            return Allowed::No(super::settings::TAKEN_OVER.into());
        }
        // What is kept past the child's conversation also holds for the
        // person's own, so no agent decides it, whatever it may do itself.
        if self.ceiling.is_some() && answer_outlasts_chat(request, action) {
            // Once it is withheld, only this says what the answer is called.
            let label = request
                .actions
                .iter()
                .find(|choice| choice.id == action)
                .map(|choice| choice.label.trim())
                .filter(|label| !label.is_empty() && *label != action)
                .map(|label| format!(" ({label})"))
                .unwrap_or_default();
            return Allowed::No(format!(
                "Only a person can give the answer {action}{label}, which is kept for later chats too. Choose one that ends with this chat, or ask the person to answer it in cagents; the child stays yours."
            ));
        }
        // Only an agent that runs with nothing asking may grant what its
        // child asked for. Any agent may refuse it, as the provider's
        // adapter reads the action. A plan approved into a mode the agent
        // could start its child in grants no more than that start would.
        let plan_mode = (request.kind == chat::RequestKind::Plan)
            .then(|| chat::plan_approval_mode(action))
            .flatten();
        if answer_grants(self.provider, request.kind)
            && let Some(ceiling) = &self.ceiling
            && !ceiling.may_approve()
            && !plan_mode.is_some_and(|mode| ceiling.may_approve_plan(self.provider, mode))
        {
            return Allowed::IfRefusing(match plan_mode {
                Some(mode) => ceiling.plan_approval_refusal(mode, &self.plans(request, ceiling)),
                None => ceiling.approval_refusal(),
            });
        }
        if let Some(ask_again) = &self.ended {
            return Allowed::IfRefusing(self.ended_refusal(request, ask_again));
        }
        Allowed::Yes
    }

    /// The approvals of a plan the caller may still give under `ceiling`.
    fn plans<'a>(&self, request: &'a chat::Request, ceiling: &Ceiling) -> Vec<&'a str> {
        if self.ended.is_some() {
            return Vec::new();
        }
        request
            .actions
            .iter()
            .map(|choice| choice.id.as_str())
            .filter(|id| {
                chat::plan_approval_mode(id)
                    .is_some_and(|mode| ceiling.may_approve_plan(self.provider, mode))
            })
            .collect()
    }

    /// Why an agent can't grant what its child asks after its run, and what
    /// it can do instead.
    fn ended_refusal(&self, request: &chat::Request, ask_again: &str) -> String {
        let refusable = request
            .actions
            .iter()
            .any(|choice| request.refused_by(self.provider, choice));
        if refusable {
            format!(
                "The child's run has ended, so you can only refuse this request. Refuse it, then {ask_again}, or ask the person to answer it in the child's pane in cagents."
            )
        } else {
            "The child's run has ended, so you could only refuse this request, and cagents knows none of its answers to do that. Ask the person to answer it in the child's pane in cagents.".into()
        }
    }

    /// Leaves in `request` the answers that would be accepted from the
    /// caller, and says at the end of its description why others are missing.
    pub fn offer(&self, request: &mut chat::Request) {
        let mut only_refusing = None;
        let mut refused = None;
        let offered: Vec<_> = request
            .actions
            .iter()
            .filter(|choice| match self.allowed(request, &choice.id) {
                Allowed::Yes => true,
                Allowed::IfRefusing(_) if request.refused_by(self.provider, choice) => true,
                Allowed::IfRefusing(why) => {
                    only_refusing.get_or_insert(why);
                    false
                }
                Allowed::No(why) => {
                    refused.get_or_insert(why);
                    false
                }
            })
            .cloned()
            .collect();
        let Some(why) = only_refusing.or(refused) else {
            return;
        };
        request.actions = offered;
        if let Some(subject) = &mut request.subject {
            let actions = &request.actions;
            let withheld = |id: &mut String| !actions.iter().any(|choice| choice.id == *id);
            subject.allows.take_if(withheld);
            subject.refuses.take_if(withheld);
        }
        request
            .description
            .truncate(request.description.trim_end().len());
        if !request.description.is_empty() {
            request.description.push_str("\n\n");
        }
        request.description.push_str(&why);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat::{Choice, Request, RequestKind};

    const ENDED: &str = "The child's run has ended, so you can only refuse this request. Refuse it, then send the child a new message that asks for the work again, or ask the person to answer it in the child's pane in cagents.";

    /// Of a lead whose own session asks for nothing.
    fn unlimited(provider: Provider, ended: bool) -> Answers {
        Answers {
            provider,
            taken_over: false,
            ended: ended.then(|| ASK_AGAIN.into()),
            ceiling: Some(Ceiling::confirmed(
                Provider::Claude,
                Some("bypassPermissions"),
            )),
        }
    }

    /// A request with `actions`, each an ID, label and description.
    fn asks(kind: RequestKind, actions: &[(&str, &str, &str)]) -> Request {
        Request {
            kind,
            id: "request".into(),
            title: "Asks".into(),
            description: "What it asks\n".into(),
            fields: Vec::new(),
            actions: actions
                .iter()
                .map(|(id, label, description)| Choice {
                    id: (*id).into(),
                    label: (*label).into(),
                    description: (*description).into(),
                })
                .collect(),
            subject: None,
        }
    }

    /// The answers `answers` leaves of `request`, and its description.
    fn offered(answers: &Answers, mut request: Request) -> (Vec<String>, String) {
        answers.offer(&mut request);
        let ids = request.actions.into_iter().map(|choice| choice.id);
        (ids.collect(), request.description)
    }

    #[test]
    fn an_ended_run_leaves_each_providers_own_refusals() {
        let approval = RequestKind::Approval;
        for (provider, request, left) in [
            (
                Provider::Claude,
                asks(
                    approval,
                    &[
                        ("allow", "Allow once", ""),
                        ("deny", "Deny", ""),
                        ("allow_session", "Allow in this chat", "Allows Bash."),
                    ],
                ),
                vec!["deny"],
            ),
            // Codex's decisions are known by their place alone.
            (
                Provider::Codex,
                asks(
                    approval,
                    &[
                        ("decision-0", "Allow once", ""),
                        ("decision-1", "Always deny example.com", "Remembers it."),
                        ("decision-2", chat::DENY_AND_STOP, ""),
                    ],
                ),
                vec!["decision-2"],
            ),
            // An ACP agent's IDs and names are its own words.
            (
                Provider::Antigravity,
                asks(
                    approval,
                    &[
                        ("deny", "Deny", chat::ACP_ALLOW_ONCE_DESCRIPTION),
                        ("allow", "Allow", chat::ACP_REJECT_ONCE_DESCRIPTION),
                        ("reject", "Reject", ""),
                    ],
                ),
                vec!["allow"],
            ),
            (
                Provider::Omp,
                asks(
                    RequestKind::Question,
                    &[("submit", "Submit", ""), ("cancel", "Cancel", "")],
                ),
                vec!["cancel"],
            ),
        ] {
            let (ids, description) = offered(&unlimited(provider, true), request.clone());
            assert_eq!(ids, left, "{provider:?}");
            assert_eq!(description, format!("What it asks\n\n{ENDED}"));
            for choice in &request.actions {
                assert_ne!(
                    unlimited(provider, true).allowed(&request, &choice.id),
                    Allowed::Yes
                );
            }
        }
    }

    #[test]
    fn an_interrupted_run_is_followed_up_as_a_new_message_to_it_must_be() {
        let mut run = Run {
            id: crate::model::RunId::new(),
            agent: crate::model::AgentId::new(),
            state: State::Succeeded,
            revision: 0,
            accepted_ms: 0,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        };
        assert_eq!(ask_again(&run), ASK_AGAIN);
        run.state = State::Interrupted;
        let command = format!(
            "`cagents agent send {} --acknowledge-interrupted {} PROMPT`",
            run.agent, run.id
        );
        let answers = Answers {
            ended: Some(ask_again(&run)),
            ..unlimited(Provider::Claude, true)
        };
        let request = asks(
            RequestKind::Approval,
            &[("allow", "Allow once", ""), ("deny", "Deny", "")],
        );
        let (ids, description) = offered(&answers, request);
        assert_eq!(ids, ["deny"]);
        assert!(description.contains(&command), "{description}");
        assert!(!description.contains(ASK_AGAIN), "{description}");
    }

    #[test]
    fn a_request_nothing_refuses_is_left_to_the_person() {
        let question = asks(RequestKind::Question, &[("submit", "Submit answers", "")]);
        let (ids, description) = offered(&unlimited(Provider::Codex, true), question.clone());
        assert!(ids.is_empty());
        assert!(
            description.ends_with(
                "cagents knows none of its answers to do that. Ask the person to answer it in the child's pane in cagents."
            ),
            "{description}"
        );
        let running = unlimited(Provider::Codex, false);
        let mut untouched = question.clone();
        running.offer(&mut untouched);
        assert_eq!(untouched, question);
    }

    #[test]
    fn no_agent_is_offered_an_answer_kept_for_later_chats_and_a_person_is() {
        let request = asks(
            RequestKind::Approval,
            &[
                ("decision-0", "Allow once", ""),
                ("decision-1", "Always allow \u{201c}cargo\u{201d}", "Kept."),
                ("decision-2", "Deny", ""),
            ],
        );
        let mut answers = unlimited(Provider::Codex, false);
        let (ids, description) = offered(&answers, request.clone());
        assert_eq!(ids, ["decision-0", "decision-2"]);
        assert!(
            description.contains("Only a person can give the answer decision-1 (Always allow \u{201c}cargo\u{201d}), which"),
            "{description}"
        );
        answers.ceiling = None;
        let mut all = request.clone();
        answers.offer(&mut all);
        assert_eq!(all, request);
    }

    #[test]
    fn a_limited_lead_is_offered_a_plan_only_in_modes_it_may_start_while_the_run_goes_on() {
        let plan = asks(
            RequestKind::Plan,
            &[
                ("approve:manual", "Approve", ""),
                ("approve:acceptEdits", "Approve and accept edits", ""),
                ("deny", "Keep planning", ""),
            ],
        );
        let mut answers = Answers {
            ceiling: Some(Ceiling::confirmed(Provider::Claude, Some("default"))),
            ..unlimited(Provider::Claude, false)
        };
        let (ids, description) = offered(&answers, plan.clone());
        assert_eq!(ids, ["approve:manual", "deny"]);
        assert!(
            description.contains("It can approve with `approve:manual`"),
            "{description}"
        );
        answers.ended = Some(ASK_AGAIN.into());
        let (ids, description) = offered(&answers, plan.clone());
        assert_eq!(ids, ["deny"]);
        assert!(!description.contains("It can approve"), "{description}");
        let Allowed::IfRefusing(why) = answers.allowed(&plan, "approve:acceptEdits") else {
            panic!("an ended run approves no plan")
        };
        assert!(why.contains("It can only keep the child planning"), "{why}");
        // Once a person has the child, they answer all it asks.
        answers.taken_over = true;
        let (ids, description) = offered(&answers, plan);
        assert!(ids.is_empty());
        assert!(
            description.ends_with(super::super::settings::TAKEN_OVER),
            "{description}"
        );
    }
}
