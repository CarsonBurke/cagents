use crate::model::agent_recovery::{AgentProcessIdentity, HintSource, recipe_from_hint};

/// What a terminal's worker knows of the agent there, or once that has left,
/// of the last one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LastAgentHint {
    /// No look has shown a resume hint. One recorded before this worker
    /// started can still be the agent's.
    Unseen,
    Seen(String),
    /// An agent runs here that no look has shown the hint of. What was
    /// recorded before is another agent's.
    Unidentified,
}

/// The agent last seen in a terminal, kept once it has left.
#[derive(Debug, Default)]
pub(super) struct LastAgent {
    /// What the latest look recognized.
    now: Option<String>,
    /// The agent the latest look saw, whether or not it had a hint.
    running: Option<AgentProcessIdentity>,
    /// The first agent seen here, the only one that can have run before this
    /// worker started.
    first: Option<AgentProcessIdentity>,
    /// None ran here before that one was seen, so it started later too.
    first_is_new: bool,
    kept: Option<Kept>,
}

#[derive(Debug)]
struct Kept {
    hint: String,
    process: AgentProcessIdentity,
    /// The agent itself, where `process` is the launcher that started it.
    agent: Option<AgentProcessIdentity>,
    evidence: Evidence,
}

impl Kept {
    fn is_of(&self, agent: AgentProcessIdentity) -> bool {
        self.agent == Some(agent) || self.process == agent
    }
}

/// What says which conversation an agent is in, the weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    None,
    CommandLine,
    Process,
}

impl LastAgent {
    /// A look read all that runs here, and none of it is an agent.
    pub(super) fn none_runs(&mut self) {
        self.first_is_new |= self.first.is_none();
    }

    /// Remembers the agent a look saw and what it recognized, if anything.
    ///
    /// An agent on its way out lets go of its conversation before it is gone:
    /// it closes its files itself, or the kernel does. A look in between finds
    /// it in none, or in the one its command line names, which it may have
    /// left long ago. Neither says anything against the one it showed.
    pub(super) fn look(
        &mut self,
        running: Option<AgentProcessIdentity>,
        found: Option<(&str, HintSource)>,
    ) {
        self.now = found.map(|(hint, _)| hint.to_owned());
        self.running = running;
        self.first = self.first.or(running);
        let Some((hint, HintSource { process, shown })) = found else {
            return;
        };
        let evidence = match recipe_from_hint(hint) {
            None => Evidence::None,
            Some(_) if shown => Evidence::Process,
            Some(_) => Evidence::CommandLine,
        };
        if let Some(kept) = &mut self.kept
            && process == kept.process
            && evidence < kept.evidence
        {
            kept.agent = running.or(kept.agent);
            return;
        }
        self.kept = Some(Kept {
            hint: hint.to_owned(),
            process,
            agent: running,
            evidence,
        });
    }

    /// The agent that is here, or the one that was once it has `left` or the
    /// latest look found none. One whose hint the latest look couldn't resolve
    /// is still in the conversation it showed before, never in another's.
    pub(super) fn hint(&self, left: bool) -> LastAgentHint {
        let running = self.running.filter(|_| !left);
        match (&self.now, &self.kept) {
            (Some(now), _) if !left => LastAgentHint::Seen(now.clone()),
            (_, Some(kept)) if running.is_none_or(|agent| kept.is_of(agent)) => {
                LastAgentHint::Seen(kept.hint.clone())
            }
            (_, None) if running.is_none() || running == self.first && !self.first_is_new => {
                LastAgentHint::Unseen
            }
            _ => LastAgentHint::Unidentified,
        }
    }
}

/// Whether `found` names a conversation its agent is known to have left.
///
/// A command line never changes, so what it says of a conversation is all
/// there is until the agent shows another, or that it is in none that is
/// saved. Once `last` says something else of the same process, an agent on
/// its way out, which has let go of that evidence, can't bring back the
/// conversation it was started in.
pub(super) fn names_a_conversation_it_left(
    last: Option<(&str, &AgentProcessIdentity)>,
    found: Option<&str>,
    source: HintSource,
) -> bool {
    last.zip(found).is_some_and(|((last, process), found)| {
        !source.shown
            && *process == source.process
            && last != found
            && recipe_from_hint(found).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::{LastAgent, LastAgentHint, names_a_conversation_it_left};
    use crate::model::{
        LaunchRecipe,
        agent_recovery::{
            AgentProcessIdentity, HintSource, observed_hint_from_launch, recipe_from_hint,
        },
    };

    fn hint(arguments: &[&str]) -> String {
        observed_hint_from_launch(&LaunchRecipe {
            program: "agy".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        })
        .unwrap()
    }

    fn source(pid: i32, start: u64, shown: bool) -> HintSource {
        HintSource {
            process: AgentProcessIdentity { pid, start },
            shown,
        }
    }

    fn seen(hint: &str) -> LastAgentHint {
        LastAgentHint::Seen(hint.into())
    }

    fn look(last: &mut LastAgent, hint: &str, source: HintSource) {
        last.look(Some(source.process), Some((hint, source)));
    }

    #[test]
    fn a_leaving_agent_does_not_bring_back_the_conversation_it_was_started_in() {
        let launched = hint(&["--conversation", "45b36806-695e-4c11-a704-bccc3406e757"]);
        let shown = hint(&["--conversation", "5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"]);
        let cleared = serde_json::json!({
            "version": 2,
            "recipe": recipe_from_hint(&launched).unwrap(),
        })
        .to_string();
        let agent = source(7, 5, false).process;
        let left = |last: &str, found: &str, source| {
            names_a_conversation_it_left(Some((last, &agent)), Some(found), source)
        };
        for last in [&cleared, &shown] {
            assert!(left(last, &launched, source(7, 5, false)));
            // It went back there itself.
            assert!(!left(last, &launched, source(7, 5, true)));
            // Another agent was started there.
            assert!(!left(last, &launched, source(8, 5, false)));
        }
        assert!(!left(&launched, &launched, source(7, 5, false)));
        assert!(!left(&launched, &cleared, source(7, 5, false)));
        assert!(!names_a_conversation_it_left(
            None,
            Some(&launched),
            source(7, 5, false)
        ));
    }

    #[test]
    fn an_agent_is_remembered_in_the_conversation_it_let_go_of() {
        let launched = hint(&["--conversation", "45b36806-695e-4c11-a704-bccc3406e757"]);
        let first = hint(&["--conversation", "5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"]);
        let second = hint(&["--conversation", "9f2ae1b0-52d4-4f0e-8d3a-6f1f1f0c2b11"]);
        let none = hint(&[]);
        let mut last = LastAgent::default();
        assert_eq!(last.hint(false), LastAgentHint::Unseen);

        // Before it shows a conversation, its command line is all there is.
        look(&mut last, &launched, source(7, 5, false));
        assert_eq!(last.hint(true), seen(&launched));

        // It moves from one conversation to another.
        for conversation in [&first, &second] {
            look(&mut last, conversation, source(7, 5, true));
            assert_eq!(last.hint(true), seen(conversation));
        }

        // On its way out it shows none. While it is still here, it is in no
        // conversation we know of.
        for left in [&launched, &none] {
            look(&mut last, left, source(7, 5, false));
            assert_eq!(last.hint(false), seen(left));
            assert_eq!(last.hint(true), seen(&second));
        }
        last.look(None, None);
        assert_eq!(last.hint(false), seen(&second));

        // Another agent, though its process ID is the same.
        look(&mut last, &none, source(7, 9, false));
        last.look(None, None);
        assert_eq!(last.hint(false), seen(&none));

        // One that was suspended and comes back is the last one again, though
        // the one in between started later and showed more.
        look(&mut last, &second, source(8, 11, true));
        last.look(None, None);
        look(&mut last, &launched, source(7, 9, false));
        last.look(None, None);
        assert_eq!(last.hint(false), seen(&launched));
    }

    /// Two agents ran in one shell, and the second one's hint can't be
    /// resolved.
    #[test]
    fn an_agent_is_never_in_the_conversation_of_the_one_before_it() {
        let conversation = hint(&["--conversation", "5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"]);
        let (first, second) = (source(7, 5, true), source(8, 9, true));
        let mut last = LastAgent::default();

        // A hint recorded before this worker started can be the first one's.
        last.look(Some(first.process), None);
        assert_eq!(last.hint(false), LastAgentHint::Unseen);
        look(&mut last, &conversation, first);
        // It can't be resolved for a moment.
        last.look(Some(first.process), None);
        assert_eq!(last.hint(false), seen(&conversation));

        last.look(Some(second.process), None);
        assert_eq!(last.hint(false), LastAgentHint::Unidentified);
        // Both are gone, and only the first left a conversation.
        assert_eq!(last.hint(true), seen(&conversation));
        last.look(None, None);
        assert_eq!(last.hint(false), seen(&conversation));

        let mut last = LastAgent::default();
        last.look(Some(first.process), None);
        last.look(Some(second.process), None);
        assert_eq!(last.hint(false), LastAgentHint::Unidentified);
    }

    /// The agent a hint was recorded for exited before this worker's first
    /// look, and another is started later.
    #[test]
    fn an_agent_started_later_is_not_in_a_conversation_recorded_before() {
        let agent = source(8, 9, true).process;
        let mut last = LastAgent::default();
        last.none_runs();
        last.look(None, None);
        assert_eq!(last.hint(false), LastAgentHint::Unseen);
        last.look(Some(agent), None);
        assert_eq!(last.hint(false), LastAgentHint::Unidentified);
        // It left without showing one.
        assert_eq!(last.hint(true), LastAgentHint::Unseen);

        // A look that could not read everything says nothing.
        let mut last = LastAgent::default();
        last.look(None, None);
        last.look(Some(agent), None);
        assert_eq!(last.hint(false), LastAgentHint::Unseen);
        // Nor does its absence once it was seen.
        last.none_runs();
        last.look(None, None);
        last.look(Some(agent), None);
        assert_eq!(last.hint(false), LastAgentHint::Unseen);
    }

    /// A hint can come from the launcher that waits for the agent.
    #[test]
    fn an_agent_keeps_the_conversation_its_launcher_named() {
        let conversation = hint(&["--conversation", "5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"]);
        let launcher = source(7, 5, true);
        let agent = source(8, 6, true).process;
        let mut last = LastAgent::default();
        last.look(Some(agent), Some((&conversation, launcher)));
        for running in [agent, launcher.process] {
            last.look(Some(running), None);
            assert_eq!(last.hint(false), seen(&conversation));
        }
    }
}
