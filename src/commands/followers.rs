/// The automations that run a saved command, in words: what changing or
/// removing the command does to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Followers {
    /// They couldn't be read, or not yet.
    Unknown,
    Nobody,
    Named {
        names: String,
        one: bool,
    },
}

impl Followers {
    /// The followers `automations` are called, or `None` while that isn't
    /// known.
    pub fn of(automations: Option<&[String]>) -> Self {
        let Some(automations) = automations else {
            return Self::Unknown;
        };
        let names = match automations {
            [] => return Self::Nobody,
            [one] => format!("“{one}”"),
            [one, other] => format!("“{one}” and “{other}”"),
            [one, other, rest @ ..] => format!("“{one}”, “{other}” and {} more", rest.len()),
        };
        Self::Named {
            names,
            one: automations.len() == 1,
        }
    }

    /// Who does something: the automations by name, or any there may be.
    fn subject(&self) -> Option<String> {
        match self {
            Self::Unknown => Some("Any automation that runs this command".into()),
            Self::Nobody => None,
            Self::Named { names, one: true } => Some(format!("The automation {names}")),
            Self::Named { names, one: false } => Some(format!("The automations {names}")),
        }
    }

    /// What a person's own change to the instructions does to them.
    pub fn follow(&self) -> Option<String> {
        let next = match self {
            Self::Named { one: false, .. } => "their next run",
            _ => "its next run",
        };
        self.subject()
            .map(|subject| format!("{subject} will follow these instructions from {next} on."))
    }

    /// What approving an agent's change to the instructions does to them.
    pub fn unattended(&self) -> Option<String> {
        self.subject().map(|subject| {
            format!(
                "{subject} will follow these instructions unattended, with the permissions the automation has."
            )
        })
    }

    /// What becomes of those that didn't take a change up.
    pub fn wait(&self) -> Option<String> {
        self.subject().map(|subject| {
            format!(
                "{subject} won't start by itself until you have read these instructions and enabled it again."
            )
        })
    }

    /// What removing the command does to them.
    pub fn stop(&self) -> Option<String> {
        self.subject()
            .map(|subject| format!("{subject} can't run without it."))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Changing or removing a command says which automations that reaches,
    /// and where they aren't known, that there may be some.
    #[test]
    fn a_command_says_which_automations_run_it() {
        let of = |names: &[&str]| {
            let names: Vec<_> = names.iter().map(|&name| name.to_owned()).collect();
            Followers::of(Some(&names))
        };
        assert_eq!(of(&[]).stop(), None);
        assert_eq!(of(&[]).follow(), None);
        assert_eq!(of(&[]).unattended(), None);
        assert_eq!(of(&[]).wait(), None);
        assert_eq!(
            of(&["Nightly"]).stop().as_deref(),
            Some("The automation “Nightly” can't run without it.")
        );
        let many = of(&["Nightly", "Weekly", "Hourly", "Daily"]);
        assert_eq!(
            many.follow().as_deref(),
            Some(
                "The automations “Nightly”, “Weekly” and 2 more will follow these instructions from their next run on."
            )
        );
        for text in [
            Followers::of(None).stop(),
            Followers::of(None).follow(),
            Followers::of(None).unattended(),
            Followers::of(None).wait(),
        ] {
            assert!(text.unwrap().starts_with("Any automation"));
        }
    }
}
