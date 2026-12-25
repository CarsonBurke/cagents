/// An automation that runs a saved command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Follower {
    pub name: String,
    /// One that isn't starts by itself only once someone enables it, which
    /// shows them the command.
    pub enabled: bool,
    /// Why its next run won't start on the command as it is now.
    pub wont_start: Option<String>,
}

/// The automations that run a saved command, in words: what changing or
/// removing the command does to them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Followers(Option<Vec<Follower>>);

impl Followers {
    /// `None` while they aren't known.
    pub fn of(automations: Option<&[Follower]>) -> Self {
        Self(automations.map(<[_]>::to_vec))
    }

    /// What they are all called, once that is known.
    pub fn names(&self) -> Option<String> {
        let names: Vec<_> = self.0.iter().flatten().map(name).collect();
        listed(&names)
    }

    /// Who does something, of those that `who` holds for: the automations by
    /// name, or any there may be.
    fn subject(&self, who: impl Fn(&Follower) -> bool) -> Option<String> {
        let Some(automations) = &self.0 else {
            return Some("Any automation that runs this command".into());
        };
        let names: Vec<_> = automations
            .iter()
            .filter(|one| who(one))
            .map(name)
            .collect();
        let noun = if names.len() == 1 {
            "automation"
        } else {
            "automations"
        };
        listed(&names).map(|names| format!("The {noun} {names}"))
    }

    /// What a person's own change to the instructions does to them.
    pub fn follow(&self) -> Option<String> {
        self.subject(goes_on).map(|subject| {
            format!("{subject} will follow these instructions from the next run on.")
        })
    }

    /// What approving an agent's change to the instructions does to them.
    pub fn unattended(&self) -> Option<String> {
        self.subject(goes_on).map(|subject| {
            format!(
                "{subject} will follow this command unattended, with the permissions the automation has."
            )
        })
    }

    /// Those that don't go on with the command as it is now, and why, a line
    /// for each.
    pub fn wont_start(&self) -> Option<String> {
        let lines: Vec<_> = self
            .0
            .iter()
            .flatten()
            .filter_map(|one| {
                let why = one.wont_start.as_ref()?;
                Some(format!(
                    "The automation {} won't start by itself. {why}",
                    name(one)
                ))
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// What removing the command does to them.
    pub fn stop(&self) -> Option<String> {
        self.subject(|_| true)
            .map(|subject| format!("{subject} can't run without it."))
    }
}

/// Whether `automation` starts by itself on what its command says.
fn goes_on(automation: &Follower) -> bool {
    automation.enabled && automation.wont_start.is_none()
}

fn name(automation: &Follower) -> String {
    format!("“{}”", automation.name)
}

fn listed(names: &[String]) -> Option<String> {
    match names {
        [] => None,
        [one] => Some(one.clone()),
        [one, other] => Some(format!("{one} and {other}")),
        [one, other, rest @ ..] => Some(format!("{one}, {other} and {} more", rest.len())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn follower(name: &str) -> Follower {
        Follower {
            name: name.into(),
            enabled: true,
            wont_start: None,
        }
    }

    /// Changing or removing a command says which automations that reaches,
    /// and where they aren't known, that there may be some.
    #[test]
    fn a_command_says_which_automations_run_it() {
        let of = |names: &[&str]| {
            let automations: Vec<_> = names.iter().map(|&name| follower(name)).collect();
            Followers::of(Some(&automations))
        };
        assert_eq!(of(&[]).names(), None);
        assert_eq!(of(&[]).stop(), None);
        assert_eq!(of(&[]).follow(), None);
        assert_eq!(of(&[]).unattended(), None);
        assert_eq!(
            of(&["Nightly"]).stop().as_deref(),
            Some("The automation “Nightly” can't run without it.")
        );
        let many = of(&["Nightly", "Weekly", "Hourly", "Daily"]);
        assert_eq!(
            many.follow().as_deref(),
            Some(
                "The automations “Nightly”, “Weekly” and 2 more will follow these instructions from the next run on."
            )
        );
        let unknown = Followers::of(None);
        assert_eq!(unknown.names(), None);
        assert_eq!(unknown.wont_start(), None);
        for text in [unknown.stop(), unknown.follow(), unknown.unattended()] {
            assert!(text.unwrap().starts_with("Any automation"));
        }
    }

    /// Only those that start by themselves are said to follow. One that is
    /// kept from it says why, and a paused one only that it needs the command.
    #[test]
    fn an_automation_that_does_not_go_on_is_not_said_to_follow() {
        let paused = Follower {
            enabled: false,
            ..follower("Weekly")
        };
        let kept = Follower {
            wont_start: Some("It asks for \"Part\".".into()),
            ..follower("Hourly")
        };
        let all = Followers::of(Some(&[follower("Nightly"), paused.clone(), kept]));
        assert_eq!(
            all.follow().as_deref(),
            Some("The automation “Nightly” will follow these instructions from the next run on.")
        );
        assert_eq!(
            all.wont_start().as_deref(),
            Some("The automation “Hourly” won't start by itself. It asks for \"Part\".")
        );
        assert!(all.stop().unwrap().contains("“Weekly”"));
        let paused = Followers::of(Some(&[paused]));
        assert_eq!(paused.follow(), None);
        assert_eq!(paused.unattended(), None);
        assert_eq!(paused.wont_start(), None);
    }
}
