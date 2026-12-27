//! What a caller may answer of what an agent asks. Listing the requests and
//! answering one both decide by [`Answers::allowed`], so a caller is offered
//! what would be accepted from it.
use super::{
    Answerer, Authority, Run, SharedHost, State, Target, answer_grants, answer_lasts,
    caller_ceiling, chat, ownership, registry, terminals, withheld_from_agent,
};
use crate::{agent::Provider, agent_execution::permission::Ceiling};

const ASK_AGAIN: &str = "send the child a new message with `cagents agent send`";

/// Once a choice is withheld, only this says what the answer is called.
pub(super) fn choice_label(choice: &chat::Choice) -> String {
    let label = choice.label.trim();
    if !label.is_empty() && label != choice.id {
        format!(" ({label})")
    } else {
        String::new()
    }
}

/// Why an agent's run has ended and how its owner can continue afterwards.
enum Ended {
    Known {
        state: State,
        ask_again: String,
    },
    /// From [`Answers::least`], when the run's standing could not be read.
    Unknown,
}

impl Ended {
    fn of(run: &Run) -> Self {
        let ask_again = match run.state {
            // A plain message is refused until its owner acknowledges this.
            State::Interrupted => format!(
                "inspect its conversation and ask for the work again with `cagents agent send {} --acknowledge-interrupted {} PROMPT`",
                run.agent, run.id
            ),
            _ => ASK_AGAIN.into(),
        };
        Self::Known {
            state: run.state,
            ask_again,
        }
    }

    /// Why an agent can't grant what its child asks after its run, and what
    /// it can do instead.
    fn refusal(&self, request: &chat::Request) -> String {
        let state = match self {
            Self::Known { state, .. } => format!(" ({state:?})"),
            Self::Unknown => String::new(),
        };
        let refusable = request.actions.iter().any(|choice| {
            request.declined_by(choice) == Some(true)
                && !crate::automations::prompts::outlasts_chat(choice)
        });
        if refusable {
            let ask_again = match self {
                Self::Known { ask_again, .. } => ask_again.as_str(),
                Self::Unknown => ASK_AGAIN,
            };
            format!(
                "The child's run has ended{state}, so you can only refuse this request. Refuse it, then {ask_again}, or ask the person or an agent with Full approvals to answer it in cagents."
            )
        } else {
            format!(
                "The child's run has ended{state}, so you could only refuse this request, and cagents knows none of its answers to do that. Ask the person or an agent with Full approvals to answer it in cagents."
            )
        }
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
    /// Another agent gave the agent more than the caller could have. Not even
    /// a refusal goes to it then, since that too says what to do next.
    widened: bool,
    /// The caller isn't the person or a full agent, and the agent's run has
    /// ended.
    ended: Option<Ended>,
    /// The caller's permission ceiling (`None` for the person).
    ceiling: Option<Ceiling>,
    /// Whether the caller is an agent or linked session rather than the person.
    agent: bool,
    /// Whether the caller is a local agent with full access.
    full_agent: bool,
    /// Whether the caller reaches any agent (person or local full agent).
    reaches_any: bool,
}

impl Answers {
    pub fn of(host: &SharedHost, authority: &Authority, target: &Target) -> Result<Self, String> {
        let answerer = Answerer::of(host, authority)?;
        let ceiling = caller_ceiling(host, authority)?;
        let full_agent = terminals::full_agent(host, authority)?;
        let reaches_any = answerer.reaches_any();
        let taken_over = match target {
            Target::Agent(agent, _) if !reaches_any => registry(host)?
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .agent_is_interactive(agent.id)?,
            _ => false,
        };
        let widened = match (target, &ceiling) {
            (Target::Agent(agent, _), Some(ceiling)) if !reaches_any => {
                ownership::widened_past(host, agent.id, agent.spec.provider, ceiling)?
            }
            _ => false,
        };
        let ended = match target {
            Target::Agent(_, run) if run.state.is_terminal() && !reaches_any => {
                Some(Ended::of(run))
            }
            _ => None,
        };
        let agent = ceiling.is_some() || !answerer.person;
        Ok(Self {
            provider: target.provider(),
            taken_over,
            widened,
            ended,
            ceiling,
            agent,
            full_agent,
            reaches_any,
        })
    }

    /// For a caller whose standing couldn't be read: only refusals, the least
    /// an agent's owner is held to while it has the agent. Answering reads
    /// the standing again.
    pub fn least(provider: Provider) -> Self {
        Self {
            provider,
            taken_over: false,
            widened: false,
            ended: Some(Ended::Unknown),
            ceiling: Some(Ceiling::unknown()),
            agent: true,
            full_agent: false,
            reaches_any: false,
        }
    }

    /// What the caller's answer was checked against, to recheck after waiting.
    pub(super) fn rights(&self) -> super::AnswerRights {
        super::AnswerRights {
            ceiling: self.ceiling.clone(),
            reaches_any: self.reaches_any,
        }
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
        if self.widened {
            return Allowed::No(ownership::widened(self.provider));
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
        if let Some(ended) = &self.ended {
            return Allowed::IfRefusing(ended.refusal(request));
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
    pub fn offer(&self, request: &mut chat::Request) {
        let mut request_refused = None;
        let mut lasting_refused = None;
        let offered: Vec<_> = request
            .actions
            .iter()
            .filter(|choice| {
                let lasting = !self.taken_over
                    && !self.widened
                    && !request.is_marked_for_a_person()
                    && !(self.is_limited() && request.only_a_person_answers())
                    && (crate::automations::prompts::outlasts_chat(choice)
                        || (self.is_limited() && answer_lasts(request, choice)));
                match self.allowed(request, choice, &[]) {
                    Allowed::Yes => true,
                    Allowed::IfRefusing(_) if request.declined_by(choice) == Some(true) => true,
                    Allowed::IfRefusing(why) | Allowed::No(why) => {
                        if lasting {
                            lasting_refused.get_or_insert(why);
                        } else {
                            request_refused.get_or_insert(why);
                        }
                        false
                    }
                }
            })
            .cloned()
            .collect();
        let Some(why) = request_refused.or(lasting_refused) else {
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

    fn run_in(state: State) -> Run {
        Run {
            id: crate::model::RunId::new(),
            agent: crate::model::AgentId::new(),
            state,
            revision: 0,
            accepted_ms: 0,
            started_ms: None,
            finished_ms: None,
            provider_key: None,
            result: Default::default(),
        }
    }

    /// Of the person, who sees and may give every answer.
    fn person(provider: Provider) -> Answers {
        Answers {
            provider,
            taken_over: false,
            widened: false,
            ended: None,
            ceiling: None,
            agent: false,
            full_agent: false,
            reaches_any: true,
        }
    }

    /// Of a local agent with Full approvals (`reaches_any()`).
    fn local_full(provider: Provider) -> Answers {
        Answers {
            provider,
            taken_over: false,
            widened: false,
            ended: None,
            ceiling: Some(Ceiling::confirmed(
                Provider::Claude,
                Some("bypassPermissions"),
            )),
            agent: true,
            full_agent: true,
            reaches_any: true,
        }
    }

    /// Of a linked lead whose own session asks for nothing.
    fn linked_unlimited(provider: Provider, ended: Option<State>) -> Answers {
        Answers {
            provider,
            taken_over: false,
            widened: false,
            ended: ended.map(|state| Ended::of(&run_in(state))),
            ceiling: Some(Ceiling::confirmed(
                Provider::Claude,
                Some("bypassPermissions"),
            )),
            agent: true,
            full_agent: false,
            reaches_any: false,
        }
    }

    /// Of a limited local lead in `default` mode.
    fn limited(provider: Provider, ended: Option<State>) -> Answers {
        Answers {
            ceiling: Some(Ceiling::confirmed(Provider::Claude, Some("default"))),
            ..linked_unlimited(provider, ended)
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

    /// An owner refused for what another agent gave is sent to the person only
    /// where they have a mode to choose. Oh My Pi keeps the one it started in.
    #[test]
    fn a_widened_agents_owner_is_sent_to_its_modes_only_where_it_has_them() {
        for provider in [
            Provider::Claude,
            Provider::Codex,
            Provider::Antigravity,
            Provider::Muse,
            Provider::Omp,
        ] {
            let answers = Answers {
                widened: true,
                ..limited(provider, None)
            };
            let request = asks(RequestKind::Question, &[("cancel", "Cancel", "")]);
            let (left, said) = offered(&answers, request);
            assert!(left.is_empty(), "{provider:?}: {left:?}");
            assert!(said.contains("`cagents agent spawn`"), "{said}");
            assert_eq!(
                said.contains("permission mode"),
                provider != Provider::Omp,
                "{said}"
            );
        }
    }

    /// Only what lets an agent do more past the request counts against its
    /// owner. A rule that keeps refusing doesn't, where it can be told.
    #[test]
    fn only_an_answer_that_gives_more_counts_as_widening() {
        use crate::host::model::Widening::{self, Lasting};
        let (approval, plan) = (RequestKind::Approval, RequestKind::Plan);
        let mode = |mode: &str| Some(Widening::Mode(mode.into()));
        for (provider, kind, action, given) in [
            (
                Provider::Claude,
                approval,
                ("allow", "Allow once", ""),
                None,
            ),
            (Provider::Claude, approval, ("deny", "Deny", ""), None),
            (
                Provider::Claude,
                approval,
                ("allow_session", "Allow in this chat", "Allows Bash."),
                Some(Lasting),
            ),
            (Provider::Claude, plan, ("deny", "Keep planning", ""), None),
            (
                Provider::Claude,
                plan,
                ("approve:acceptEdits", "Approve", ""),
                mode("acceptEdits"),
            ),
            (
                Provider::Codex,
                approval,
                ("decision-1", "Always allow example.com", "Remembers it."),
                Some(Lasting),
            ),
            (
                Provider::Codex,
                approval,
                ("decision-1", "Always deny example.com", "Remembers it."),
                None,
            ),
            // Its own words, which may say otherwise than what it does.
            (
                Provider::Antigravity,
                approval,
                (
                    "forever",
                    chat::DENY_AND_REMEMBER,
                    chat::ACP_LASTING_DESCRIPTION,
                ),
                Some(Lasting),
            ),
        ] {
            let request = asks(kind, &[action]);
            assert_eq!(
                ownership::widening(provider, &request, &request.actions[0], &[]),
                given,
                "{provider:?} {action:?}"
            );
        }
    }

    #[test]
    fn an_ended_run_leaves_each_providers_own_refusals() {
        let approval = RequestKind::Approval;
        for state in [State::Succeeded, State::Failed] {
            let expected_ended = Ended::of(&run_in(state));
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
                            ("cancel", "Always allow", chat::ACP_LASTING_DESCRIPTION),
                            (
                                "reject_forever",
                                chat::DENY_AND_REMEMBER,
                                chat::ACP_LASTING_DESCRIPTION,
                            ),
                            ("reject", "Reject", chat::subject::UNKNOWN_ANSWER),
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
                let expected = expected_ended.refusal(&request);
                let answers = linked_unlimited(provider, Some(state));
                let (ids, description) = offered(&answers, request.clone());
                assert_eq!(ids, left, "{provider:?} {state:?}");
                assert_eq!(
                    description,
                    format!("What it asks\n\n{expected}"),
                    "{provider:?} {state:?}"
                );
                assert!(
                    description.contains(&format!("({state:?})")),
                    "{description}"
                );
                for choice in &request.actions {
                    assert_ne!(answers.allowed(&request, choice, &[]), Allowed::Yes);
                }
                // The person and a local Full-approvals agent still see every answer.
                for full in [person(provider), local_full(provider)] {
                    let mut all = request.clone();
                    full.offer(&mut all);
                    assert_eq!(all, request, "{provider:?} {state:?}");
                }
            }
        }
    }

    #[test]
    fn an_interrupted_run_is_followed_up_with_acknowledge_interrupted() {
        let run = run_in(State::Interrupted);
        let command = format!(
            "`cagents agent send {} --acknowledge-interrupted {} PROMPT`",
            run.agent, run.id
        );
        let answers = Answers {
            ended: Some(Ended::of(&run)),
            ..linked_unlimited(Provider::Claude, None)
        };
        let request = asks(
            RequestKind::Approval,
            &[("allow", "Allow once", ""), ("deny", "Deny", "")],
        );
        let (ids, description) = offered(&answers, request.clone());
        assert_eq!(ids, ["deny"]);
        assert!(description.contains("(Interrupted)"), "{description}");
        assert!(description.contains(&command), "{description}");
        assert!(!description.contains(ASK_AGAIN), "{description}");
        assert_eq!(
            answers.allowed(&request, &request.actions[0], &[]),
            Allowed::IfRefusing(Ended::of(&run).refusal(&request))
        );

        // An unrefusable request on an interrupted run offers no actions and
        // does not tell the caller to refuse it first.
        let question = asks(RequestKind::Question, &[("submit", "Submit answers", "")]);
        let answers = Answers {
            ended: Some(Ended::of(&run)),
            ..linked_unlimited(Provider::Codex, None)
        };
        let (ids, description) = offered(&answers, question);
        assert!(ids.is_empty());
        assert!(description.contains("(Interrupted)"), "{description}");
        assert!(
            description.contains("knows none of its answers to do that"),
            "{description}"
        );
        assert!(!description.contains("cagents agent send"), "{description}");
    }

    #[test]
    fn a_request_nothing_refuses_is_left_to_the_person() {
        let question = asks(RequestKind::Question, &[("submit", "Submit answers", "")]);
        let (ids, description) = offered(
            &linked_unlimited(Provider::Codex, Some(State::Succeeded)),
            question.clone(),
        );
        assert!(ids.is_empty());
        assert!(
            description.ends_with(
                "knows none of its answers to do that. Ask the person or an agent with Full approvals to answer it in cagents."
            ),
            "{description}"
        );
        for running in [
            linked_unlimited(Provider::Codex, None),
            limited(Provider::Codex, None),
        ] {
            let mut untouched = question.clone();
            running.offer(&mut untouched);
            assert_eq!(untouched, question);
        }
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
        let answers = linked_unlimited(Provider::Codex, None);
        let (ids, description) = offered(&answers, request.clone());
        assert_eq!(ids, ["decision-0", "decision-2"]);
        assert!(
            description.contains("A session of another computer can't give the answer decision-1 (Always allow \u{201c}cargo\u{201d}), which"),
            "{description}"
        );
        // A local agent with full access may give any answer the request
        // offers unless the provider marked it for a person.
        let full = local_full(Provider::Codex);
        let mut all = request.clone();
        full.offer(&mut all);
        assert_eq!(all, request);
        // What Codex marks for a person is still limited to refusal, even for
        // a local full-approvals agent, while the person still sees all.
        let mut marked = request;
        marked.subject = Some(Box::new(chat::Subject {
            notes: vec![chat::subject::PERSON_DECIDES.into()],
            ..Default::default()
        }));
        let (ids, description) = offered(&full, marked.clone());
        assert_eq!(ids, ["decision-2"]);
        assert!(
            description.contains("Codex marks it for a person"),
            "{description}"
        );
        let mut for_person = marked.clone();
        person(Provider::Codex).offer(&mut for_person);
        assert_eq!(for_person, marked);
    }

    #[test]
    fn a_limited_lead_is_offered_only_accepted_answers_on_active_and_settled_children() {
        // Tool approval with a session-lasting choice before a plain allow
        // (as in Codex `Permissions` BTreeMap order): reports the request-wide
        // ceiling refusal rather than claiming a single-request choice works.
        let permissions = asks(
            RequestKind::Approval,
            &[
                ("deny", "Deny", ""),
                ("grant-session", "Allow in this chat", ""),
                ("grant-turn", "Allow for this turn", ""),
            ],
        );
        let (ids, description) = offered(&limited(Provider::Codex, None), permissions);
        assert_eq!(ids, ["deny"]);
        assert!(
            description.contains("can't approve its child's tool requests"),
            "{description}"
        );

        // Consent request on a running child: only decline is offered.
        let consent = asks(
            RequestKind::Consent,
            &[("accept", "Submit", ""), ("decline", "Decline", "")],
        );
        let (ids, description) = offered(&limited(Provider::Codex, None), consent);
        assert_eq!(ids, ["decline"]);
        assert!(
            description.contains("can't approve its child's tool requests"),
            "{description}"
        );

        // OMP asks tool approvals as questions: limited lead may only cancel.
        let omp_question = asks(
            RequestKind::Question,
            &[("submit", "Submit", ""), ("cancel", "Cancel", "")],
        );
        let (ids, description) = offered(&limited(Provider::Omp, None), omp_question.clone());
        assert_eq!(ids, ["cancel"]);
        assert!(
            description.contains("can't approve its child's tool requests"),
            "{description}"
        );
        // Claude questions are not tool approvals, so an active run leaves both.
        let mut claude_question = omp_question;
        limited(Provider::Claude, None).offer(&mut claude_question);
        assert_eq!(
            claude_question
                .actions
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>(),
            ["submit", "cancel"]
        );

        // Unknown request kind (`only_a_person_answers`): limited lead may only
        // refuse; local full agent sees every answer.
        let mut unknown = asks(
            RequestKind::Approval,
            &[("allow", "Allow once", ""), ("deny", "Deny", "")],
        );
        unknown.subject = Some(Box::new(chat::Subject {
            unshown: chat::subject::UNKNOWN_KIND.into(),
            ..Default::default()
        }));
        let (ids, description) = offered(&limited(Provider::Codex, None), unknown.clone());
        assert_eq!(ids, ["deny"]);
        assert!(description.contains(chat::PERSON_ONLY), "{description}");
        assert!(description.contains("full access"), "{description}");
        let mut for_full = unknown.clone();
        local_full(Provider::Codex).offer(&mut for_full);
        assert_eq!(for_full, unknown);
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
        let mut answers = limited(Provider::Claude, None);
        let (ids, description) = offered(&answers, plan.clone());
        assert_eq!(ids, ["approve:manual", "deny"]);
        assert!(
            description.contains("It can approve with `approve:manual`"),
            "{description}"
        );
        answers.ended = Some(Ended::of(&run_in(State::Succeeded)));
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

    #[test]
    fn offer_strips_withheld_actions_from_subject_allows_and_refuses() {
        let mut request = asks(
            RequestKind::Approval,
            &[("allow", "Allow once", ""), ("deny", "Deny", "")],
        );
        request.subject = Some(Box::new(chat::Subject {
            allows: Some("allow".into()),
            refuses: Some("deny".into()),
            ..Default::default()
        }));

        // Person keeps both subject pointers intact.
        let mut for_person = request.clone();
        person(Provider::Claude).offer(&mut for_person);
        assert_eq!(
            for_person.subject.as_ref().unwrap().allows.as_deref(),
            Some("allow")
        );
        assert_eq!(
            for_person.subject.as_ref().unwrap().refuses.as_deref(),
            Some("deny")
        );

        // Limited lead drops `allow` and strips `subject.allows`, keeping `refuses`.
        let mut for_limited = request.clone();
        limited(Provider::Claude, None).offer(&mut for_limited);
        assert_eq!(for_limited.actions.len(), 1);
        assert_eq!(for_limited.actions[0].id, "deny");
        assert_eq!(for_limited.subject.as_ref().unwrap().allows, None);
        assert_eq!(
            for_limited.subject.as_ref().unwrap().refuses.as_deref(),
            Some("deny")
        );

        // Taken-over agent drops all actions and strips both `allows` and `refuses`.
        let mut taken_over = limited(Provider::Claude, None);
        taken_over.taken_over = true;
        let mut for_taken_over = request;
        taken_over.offer(&mut for_taken_over);
        assert!(for_taken_over.actions.is_empty());
        assert_eq!(for_taken_over.subject.as_ref().unwrap().allows, None);
        assert_eq!(for_taken_over.subject.as_ref().unwrap().refuses, None);
    }
}
