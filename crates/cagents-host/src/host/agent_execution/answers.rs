//! What a caller may answer of what an agent asks. Listing the requests and
//! answering one both decide by [`Answers::allowed`], so a caller is offered
//! what would be accepted from it.
use super::{
    Answerer, Authority, Run, SharedHost, answer_grants, answer_outlasts_chat, caller_ceiling,
    chat, registry,
};
use crate::{agent::Provider, agent_execution::permission::Ceiling};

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
    /// The caller isn't a person, and the agent's run has ended.
    ended: bool,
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
            ended: !person && run.state.is_terminal(),
            ceiling,
        })
    }

    /// Those of a caller about whom nothing could be read: any caller of an
    /// agent may give them.
    pub fn least(provider: Provider) -> Self {
        Self {
            provider,
            taken_over: false,
            ended: true,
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
            return Allowed::No(format!(
                "Only a person can give the answer {action}, which is kept for later chats too. Choose one that ends with this chat, or ask the person to answer it in cagents; the child stays yours."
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
        if self.ended {
            return Allowed::IfRefusing(self.ended_refusal(request));
        }
        Allowed::Yes
    }

    /// The approvals of a plan the caller may still give under `ceiling`.
    fn plans<'a>(&self, request: &'a chat::Request, ceiling: &Ceiling) -> Vec<&'a str> {
        if self.ended {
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
    fn ended_refusal(&self, request: &chat::Request) -> String {
        let refusable = request
            .actions
            .iter()
            .any(|choice| request.refused_by(self.provider, choice));
        if refusable {
            "The child's run has ended, so you can only refuse this request. Refuse it, then send the child a new message that asks for the work again, or ask the person to answer it in the child's pane in cagents."
        } else {
            "The child's run has ended, so you could only refuse this request, and cagents knows none of its answers to do that. Ask the person to answer it in the child's pane in cagents."
        }
        .into()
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
            ended,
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
            description.contains("Only a person can give the answer decision-1"),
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
        answers.ended = true;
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
