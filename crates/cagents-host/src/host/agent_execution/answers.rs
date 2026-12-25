//! What a caller may answer of what an agent asks. Listing the requests and
//! answering one both decide by [`Answers::allowed`], so a caller is offered
//! what would be accepted from it.
use super::{
    Answerer, Authority, SharedHost, State, Target, answer_grants, caller_ceiling, chat, registry,
    settled_run_refusal, terminals, withheld_from_agent,
};
use crate::{agent::Provider, agent_execution::permission::Ceiling};

/// Once a choice is withheld, only this says what the answer is called.
pub(super) fn choice_label(choice: &chat::Choice) -> String {
    let label = choice.label.trim();
    if !label.is_empty() && label != choice.id {
        format!(" ({label})")
    } else {
        String::new()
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
    /// The caller isn't the person or a full agent, and a person has taken
    /// the agent over.
    taken_over: bool,
    /// The caller isn't the person or a full agent, and the agent's run has
    /// ended: its terminal state, if known.
    ended: Option<Option<State>>,
    /// The caller's permission ceiling (`None` for the person).
    ceiling: Option<Ceiling>,
    /// Whether the caller is an agent or linked session rather than the person.
    agent: bool,
    /// Whether the caller is a local agent with full access.
    full_agent: bool,
}

impl Answers {
    pub fn of(host: &SharedHost, authority: &Authority, target: &Target) -> Result<Self, String> {
        let answerer = Answerer::of(host, authority)?;
        let ceiling = caller_ceiling(host, authority)?;
        let full_agent = terminals::full_agent(host, authority)?;
        let taken_over = match target {
            Target::Agent(agent, _) if !answerer.reaches_any() => registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_is_interactive(agent.id)?,
            _ => false,
        };
        let ended = match target {
            Target::Agent(_, run) if run.state.is_terminal() && !answerer.reaches_any() => {
                Some(Some(run.state))
            }
            _ => None,
        };
        let agent = ceiling.is_some() || !answerer.person;
        Ok(Self {
            provider: target.provider(),
            taken_over,
            ended,
            ceiling,
            agent,
            full_agent,
        })
    }

    /// For a caller whose standing couldn't be read: only refusals, the least
    /// an agent's owner is held to while it has the agent. Answering reads
    /// the standing again.
    pub fn least(provider: Provider) -> Self {
        Self {
            provider,
            taken_over: false,
            ended: Some(None),
            ceiling: Some(Ceiling::unknown()),
            agent: true,
            full_agent: false,
        }
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    pub fn ceiling(&self) -> Option<&Ceiling> {
        self.ceiling.as_ref()
    }

    /// Whether the caller is an agent whose own approvals are limited.
    pub fn is_limited(&self) -> bool {
        match &self.ceiling {
            Some(ceiling) => !ceiling.may_approve(),
            None => self.agent,
        }
    }

    /// Whether the caller may answer `request` with `choice` and `answers`.
    pub fn allowed(
        &self,
        request: &chat::Request,
        choice: &chat::Choice,
        answers: &[chat::Answer],
    ) -> Allowed {
        if self.taken_over {
            return Allowed::No(super::settings::TAKEN_OVER.into());
        }
        let limited = self.is_limited();
        // The conversation checks most of this as well; here the agent is
        // told what to do instead, and a helper from before that check is
        // sent nothing but a refusal.
        let withheld = self
            .agent
            .then(|| withheld_from_agent(request, choice, answers, self.provider, limited))
            .flatten();
        // One that is kept for later chats here, even if it refuses, isn't
        // for a session of another computer either.
        if self.ceiling.is_some()
            && crate::automations::prompts::outlasts_chat(choice)
            && !self.full_agent
        {
            return Allowed::No(withheld.unwrap_or_else(|| {
                let label = choice_label(choice);
                format!(
                    "A session of another computer can't give the answer {}{label}, which is kept for later chats here. Choose one that ends with this chat, or ask the person to answer it in cagents; the child stays yours.",
                    choice.id
                )
            }));
        }
        if let Some(why) = withheld {
            return Allowed::IfRefusing(why);
        }
        // Only an agent that runs with nothing asking may grant what its
        // child asked for. Any agent may refuse it, as the provider's
        // adapter reads the action. A plan approved into a mode the agent
        // could start its child in grants no more than that start would.
        let plan_mode = (request.kind == chat::RequestKind::Plan)
            .then(|| chat::plan_approval_mode(&choice.id))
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
        if let Some(state) = self.ended {
            return Allowed::IfRefusing(settled_run_refusal(state));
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

    /// Leaves in `request` the answers that would be accepted from the
    /// caller, and says at the end of its description why others are missing.
    /// `declines` reports whether the provider adapter reads a choice as
    /// turning the request down.
    pub fn offer(&self, request: &mut chat::Request, declines: impl Fn(&chat::Choice) -> bool) {
        let mut only_refusing = None;
        let mut refused = None;
        let offered: Vec<_> = request
            .actions
            .iter()
            .filter(|choice| match self.allowed(request, choice, &[]) {
                Allowed::Yes => true,
                Allowed::IfRefusing(_) if declines(choice) => true,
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

    /// Of a linked lead whose own session asks for nothing.
    fn linked_unlimited(provider: Provider, ended: bool) -> Answers {
        Answers {
            provider,
            taken_over: false,
            ended: ended.then_some(Some(State::Succeeded)),
            ceiling: Some(Ceiling::confirmed(
                Provider::Claude,
                Some("bypassPermissions"),
            )),
            agent: true,
            full_agent: false,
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
        let kind = request.kind;
        let provider = answers.provider;
        let declines = |choice: &Choice| {
            if provider.speaks_acp() && kind == RequestKind::Approval {
                choice.description == chat::ACP_REJECT_ONCE_DESCRIPTION || choice.id == "cancel"
            } else if provider == Provider::Codex {
                kind != RequestKind::Question
                    && (matches!(
                        choice.label.as_str(),
                        chat::subject::DENY | chat::subject::DENY_AND_STOP
                    ) || chat::declines(&choice.id))
            } else {
                chat::declines(&choice.id)
            }
        };
        answers.offer(&mut request, declines);
        let ids = request.actions.into_iter().map(|choice| choice.id);
        (ids.collect(), request.description)
    }

    #[test]
    fn an_ended_run_leaves_each_providers_own_refusals() {
        let approval = RequestKind::Approval;
        let ended = settled_run_refusal(Some(State::Succeeded));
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
            (
                Provider::Codex,
                asks(
                    approval,
                    &[
                        ("decision-0", "Allow once", ""),
                        ("decision-1", "Always deny example.com", "Remembers it."),
                        ("decision-2", chat::subject::DENY_AND_STOP, ""),
                    ],
                ),
                vec!["decision-2"],
            ),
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
            let (ids, description) = offered(&linked_unlimited(provider, true), request.clone());
            assert_eq!(ids, left, "{provider:?}");
            assert_eq!(description, format!("What it asks\n\n{ended}"));
            for choice in &request.actions {
                assert_ne!(
                    linked_unlimited(provider, true).allowed(&request, choice, &[]),
                    Allowed::Yes
                );
            }
        }
    }

    #[test]
    fn a_request_nothing_refuses_is_left_to_the_person() {
        let question = asks(RequestKind::Question, &[("submit", "Submit answers", "")]);
        let (ids, description) =
            offered(&linked_unlimited(Provider::Codex, true), question.clone());
        assert!(ids.is_empty());
        assert!(
            description.ends_with(&settled_run_refusal(Some(State::Succeeded))),
            "{description}"
        );
        let running = linked_unlimited(Provider::Codex, false);
        let mut untouched = question.clone();
        running.offer(&mut untouched, |choice| chat::declines(&choice.id));
        assert_eq!(untouched, question);
    }

    #[test]
    fn a_linked_session_is_not_offered_an_answer_kept_for_later_chats_and_a_full_agent_is() {
        let request = asks(
            RequestKind::Approval,
            &[
                ("decision-0", "Allow once", ""),
                ("decision-1", "Always allow \u{201c}cargo\u{201d}", "Kept."),
                ("decision-2", "Deny", ""),
            ],
        );
        let mut answers = linked_unlimited(Provider::Codex, false);
        let (ids, description) = offered(&answers, request.clone());
        assert_eq!(ids, ["decision-0", "decision-2"]);
        assert!(
            description.contains("A session of another computer can't give the answer decision-1 (Always allow \u{201c}cargo\u{201d}), which"),
            "{description}"
        );
        // A local agent with full access may give any answer the request
        // offers unless the provider marked it for a person.
        answers.full_agent = true;
        let mut all = request.clone();
        answers.offer(&mut all, |choice| chat::declines(&choice.id));
        assert_eq!(all, request);
        // What Codex marks for a person is still limited to refusal.
        let mut marked = request.clone();
        marked.subject = Some(Box::new(chat::Subject {
            notes: vec![chat::subject::PERSON_DECIDES.into()],
            ..Default::default()
        }));
        let (ids, description) = offered(&answers, marked);
        assert_eq!(ids, ["decision-2"]);
        assert!(
            description.contains("Codex marks it for a person"),
            "{description}"
        );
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
            ..linked_unlimited(Provider::Claude, false)
        };
        let (ids, description) = offered(&answers, plan.clone());
        assert_eq!(ids, ["approve:manual", "deny"]);
        assert!(
            description.contains("It can approve with `approve:manual`"),
            "{description}"
        );
        answers.ended = Some(Some(State::Succeeded));
        let (ids, description) = offered(&answers, plan.clone());
        assert_eq!(ids, ["deny"]);
        assert!(!description.contains("It can approve"), "{description}");
        let Allowed::IfRefusing(why) = answers.allowed(&plan, &plan.actions[1], &[]) else {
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
