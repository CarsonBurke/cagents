use crate::model::agent_recovery::{AgentProcess, AgentProcessIdentity, recipe_from_hint};

/// The agent last seen in a terminal, kept once it has left.
#[derive(Debug, Default)]
pub(super) struct LastAgent {
    hint: Option<String>,
    process: Option<AgentProcessIdentity>,
}

impl LastAgent {
    /// Remembers a look that recognized an agent by `hint`.
    ///
    /// An agent on its way out lets go of its conversation before it is gone:
    /// it closes its files itself, or the kernel does, after the memory that
    /// tells which program it is. A look in between recognizes an agent in no
    /// conversation, which says nothing against the one it was in. Only
    /// another agent's look does.
    pub(super) fn seen(&mut self, hint: &str, process: Option<&AgentProcess>) {
        let process = process.map(AgentProcess::identity);
        let same = process.is_none() || process == self.process;
        if same && self.hint.as_deref().is_some_and(names_conversation) && !names_conversation(hint)
        {
            return;
        }
        self.hint = Some(hint.to_owned());
        self.process = process;
    }

    pub(super) fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
}

fn names_conversation(hint: &str) -> bool {
    recipe_from_hint(hint).is_some()
}

#[cfg(test)]
mod tests {
    use super::LastAgent;
    use crate::{
        agent::Provider,
        model::{
            LaunchRecipe,
            agent_recovery::{AgentProcess, observed_hint_from_launch},
        },
    };

    fn agy(arguments: &[&str]) -> LaunchRecipe {
        LaunchRecipe {
            program: "agy".into(),
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }
    }

    fn process(pid: i32, start: u64) -> AgentProcess {
        AgentProcess {
            pid,
            start,
            provider: Provider::Antigravity,
            launch: agy(&[]),
            recovery: agy(&[]),
        }
    }

    #[test]
    fn an_agent_is_remembered_in_the_conversation_it_let_go_of() {
        let conversation = |id| observed_hint_from_launch(&agy(&["--conversation", id])).unwrap();
        let first = conversation("45b36806-695e-4c11-a704-bccc3406e757");
        let second = conversation("5f0f4c3e-0b0b-4b7e-9d1c-3a0f7d1f7a55");
        let none = observed_hint_from_launch(&agy(&[])).unwrap();
        let mut last = LastAgent::default();
        assert_eq!(last.hint(), None);

        last.seen(&none, Some(&process(7, 1)));
        assert_eq!(last.hint(), Some(none.as_str()));
        last.seen(&first, Some(&process(7, 1)));
        // It closed its own files, then the kernel took its memory.
        last.seen(&none, Some(&process(7, 1)));
        last.seen(&none, None);
        assert_eq!(last.hint(), Some(first.as_str()));

        // It moved to another conversation.
        last.seen(&second, Some(&process(7, 1)));
        assert_eq!(last.hint(), Some(second.as_str()));

        // Another agent, though its process ID is the same.
        last.seen(&none, Some(&process(7, 2)));
        assert_eq!(last.hint(), Some(none.as_str()));
    }
}
