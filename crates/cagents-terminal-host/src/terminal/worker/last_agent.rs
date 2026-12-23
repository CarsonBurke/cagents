use crate::model::agent_recovery::{AgentProcessIdentity, HintSource, recipe_from_hint};

/// The agent last seen in a terminal, kept once it has left.
#[derive(Debug, Default)]
pub(super) struct LastAgent {
    /// What the latest look recognized.
    now: Option<String>,
    kept: Option<Kept>,
}

#[derive(Debug)]
struct Kept {
    hint: String,
    process: AgentProcessIdentity,
    evidence: Evidence,
}

/// What says which conversation an agent is in, the weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Evidence {
    None,
    CommandLine,
    Process,
}

impl LastAgent {
    /// Remembers what a look recognized, if anything.
    ///
    /// An agent on its way out lets go of its conversation before it is gone:
    /// it closes its files itself, or the kernel does. A look in between finds
    /// it in none, or in the one its command line names, which it may have
    /// left long ago. Neither says anything against the one it showed.
    pub(super) fn look(&mut self, found: Option<(&str, HintSource)>) {
        self.now = found.map(|(hint, _)| hint.to_owned());
        let Some((hint, HintSource { process, shown })) = found else {
            return;
        };
        let evidence = match recipe_from_hint(hint) {
            None => Evidence::None,
            Some(_) if shown => Evidence::Process,
            Some(_) => Evidence::CommandLine,
        };
        if self
            .kept
            .as_ref()
            .is_some_and(|kept| process == kept.process && evidence < kept.evidence)
        {
            return;
        }
        self.kept = Some(Kept {
            hint: hint.to_owned(),
            process,
            evidence,
        });
    }

    /// The agent that is here, or the one that was once it has `left` or the
    /// latest look found none.
    pub(super) fn hint(&self, left: bool) -> Option<&str> {
        self.now
            .as_deref()
            .filter(|_| !left)
            .or_else(|| self.kept.as_ref().map(|kept| kept.hint.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::LastAgent;
    use crate::model::{
        LaunchRecipe,
        agent_recovery::{AgentProcessIdentity, HintSource, observed_hint_from_launch},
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

    #[test]
    fn an_agent_is_remembered_in_the_conversation_it_let_go_of() {
        let launched = hint(&["--conversation", "45b36806-695e-4c11-a704-bccc3406e757"]);
        let first = hint(&["--conversation", "5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55"]);
        let second = hint(&["--conversation", "9f2ae1b0-52d4-4f0e-8d3a-6f1f1f0c2b11"]);
        let none = hint(&[]);
        let mut last = LastAgent::default();
        assert_eq!(last.hint(false), None);

        // Before it shows a conversation, its command line is all there is.
        last.look(Some((&launched, source(7, 5, false))));
        assert_eq!(last.hint(true), Some(launched.as_str()));

        // It moves from one conversation to another.
        for conversation in [&first, &second] {
            last.look(Some((conversation, source(7, 5, true))));
            assert_eq!(last.hint(true), Some(conversation.as_str()));
        }

        // On its way out it shows none. While it is still here, it is in no
        // conversation we know of.
        for left in [&launched, &none] {
            last.look(Some((left, source(7, 5, false))));
            assert_eq!(last.hint(false), Some(left.as_str()));
            assert_eq!(last.hint(true), Some(second.as_str()));
        }
        last.look(None);
        assert_eq!(last.hint(false), Some(second.as_str()));

        // Another agent, though its process ID is the same.
        last.look(Some((&none, source(7, 9, false))));
        last.look(None);
        assert_eq!(last.hint(false), Some(none.as_str()));

        // One that was suspended and comes back is the last one again, though
        // the one in between started later and showed more.
        last.look(Some((&second, source(8, 11, true))));
        last.look(None);
        last.look(Some((&launched, source(7, 9, false))));
        last.look(None);
        assert_eq!(last.hint(false), Some(launched.as_str()));
    }
}
