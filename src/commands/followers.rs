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

    /// Who does something, of those that `who` holds for, each by name, or any
    /// there may be; and the word that stands for them after that.
    fn subject(&self, who: impl Fn(&Follower) -> bool) -> Option<(String, &'static str)> {
        let Some(automations) = &self.0 else {
            return Some(("Any automation that runs this command".into(), "it"));
        };
        let names: Vec<_> = automations
            .iter()
            .filter(|one| who(one))
            .map(name)
            .collect();
        let (noun, they) = if names.len() == 1 {
            ("automation", "it")
        } else {
            ("automations", "they")
        };
        listed(&names).map(|names| (format!("The {noun} {names}"), they))
    }

    /// What a person's own change to the instructions would do to them. It
    /// names every enabled one: the change may be what lets one start that
    /// can't now.
    pub fn follow(&self) -> Option<String> {
        self.subject(|one| one.enabled).map(|(subject, they)| {
            format!(
                "{subject} will follow these instructions from the next run on, if {they} can run them."
            )
        })
    }

    /// What approving an agent's change to the instructions would do to them:
    /// as with [`Self::follow`], to every enabled one.
    pub fn unattended(&self) -> Option<String> {
        self.subject(|one| one.enabled).map(|(subject, they)| {
            format!(
                "{subject} will follow this command unattended, if {they} can run it, with the permissions the automation has."
            )
        })
    }

    /// Those that go on with the instructions, once they are changed.
    /// [`Self::wont_start`] has the others.
    pub fn followed(&self) -> Option<String> {
        if self.0.is_none() {
            return self.follow();
        }
        self.subject(goes_on).map(|(subject, _)| {
            format!("{subject} will follow these instructions from the next run on.")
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
            .map(|(subject, _)| format!("{subject} can't run without it."))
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
        [others @ .., last] => Some(format!("{} and {last}", others.join(", "))),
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
        // Each is named, however many: approving is agreeing to all of them.
        let many = of(&["Nightly", "Weekly", "Hourly", "Daily"]);
        assert_eq!(
            many.follow().as_deref(),
            Some(
                "The automations “Nightly”, “Weekly”, “Hourly” and “Daily” will follow these instructions from the next run on, if they can run them."
            )
        );
        let unknown = Followers::of(None);
        assert_eq!(unknown.names(), None);
        assert_eq!(unknown.wont_start(), None);
        for text in [
            unknown.stop(),
            unknown.follow(),
            unknown.unattended(),
            unknown.followed(),
        ] {
            assert!(text.unwrap().starts_with("Any automation"));
        }
    }

    /// Before a change every enabled one is named, also one that can't start
    /// now, since the change may be what lets it. After it, only those that go
    /// on are said to, and one that is kept from it says why. A paused one only
    /// needs the command.
    #[test]
    fn an_automation_that_cannot_start_is_named_before_a_change() {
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
            Some(
                "The automations “Nightly” and “Hourly” will follow these instructions from the next run on, if they can run them."
            )
        );
        assert_eq!(
            all.unattended().as_deref(),
            Some(
                "The automations “Nightly” and “Hourly” will follow this command unattended, if they can run it, with the permissions the automation has."
            )
        );
        assert_eq!(
            all.followed().as_deref(),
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
        assert_eq!(paused.followed(), None);
        assert_eq!(paused.wont_start(), None);
    }
}
