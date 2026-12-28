//! What a copy of an automation takes along, for the window and the CLI.

use super::{Definition, MAX_NAME_BYTES};
use std::path::PathBuf;

impl Definition {
    /// A new automation that does what this one does, under the first name
    /// for a copy that isn't `taken`. What only suits the original stays with
    /// it: the built-in it began as, its place in the sidebar, the channel its
    /// runs show in, a folder cagents made for it alone, and an account that
    /// nobody chose, which naming it would make a choice.
    pub fn duplicate(&self, taken: impl Fn(&str) -> bool) -> Self {
        let mut copy = self.clone();
        copy.name = copy_name(&self.name, taken);
        copy.builtin = None;
        copy.visibility = None;
        copy.bot.pinned = false;
        copy.agent.target.placement = None;
        if !self.account_chosen {
            copy.agent.account = None;
        }
        if copy.bot.project_agnostic {
            // The daemon makes the copy a folder of its own.
            copy.agent.target.repository = PathBuf::new();
            copy.agent.target.directory = PathBuf::new();
        }
        copy
    }
}

/// `name` as the first copy of it that isn't `taken` is called: "Review copy",
/// then "Review copy 2". A copy is copied under the name it was copied from.
fn copy_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let base = match name.rsplit_once(" copy") {
        Some((base, "")) => base,
        Some((base, number))
            if number
                .strip_prefix(' ')
                .is_some_and(|number| number.parse::<u32>().is_ok()) =>
        {
            base
        }
        _ => name,
    };
    (1_u32..)
        .map(|number| {
            let suffix = match number {
                1 => " copy".to_owned(),
                _ => format!(" copy {number}"),
            };
            let room = base.floor_char_boundary(MAX_NAME_BYTES - suffix.len());
            format!("{}{suffix}", base[..room].trim_end())
        })
        .find(|name| !taken(name))
        .expect("fewer automations than numbers")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::{Visibility, builtin};

    #[test]
    fn a_copy_is_named_after_its_original_until_the_name_is_free() {
        let named = |name: &str, taken: &[&str]| copy_name(name, |name| taken.contains(&name));
        assert_eq!(named("Review", &[]), "Review copy");
        assert_eq!(named("Review", &["Review copy"]), "Review copy 2");
        assert_eq!(named("Review copy", &["Review copy"]), "Review copy 2");
        let taken = ["Review copy", "Review copy 2"];
        assert_eq!(named("Review copy 2", &taken), "Review copy 3");
        assert_eq!(named("Edit copy text", &[]), "Edit copy text copy");
        let long = "é".repeat(MAX_NAME_BYTES);
        let copied = named(&long, &[]);
        assert!(copied.len() <= MAX_NAME_BYTES && copied.ends_with("é copy"));
    }

    #[test]
    fn a_copy_leaves_what_only_suits_the_original() {
        let mut original = crate::automations::share::tests::definition();
        original.builtin = Some(builtin::Reference {
            key: builtin::MERGED_WORKTREES.into(),
            version: 1,
        });
        original.visibility = Some(Visibility::Headless);
        original.bot.pinned = true;
        original.agent.target.placement = Some(crate::agent_execution::Placement::Channel(
            crate::model::ChannelId::new(),
        ));
        let copy = original.duplicate(|_| false);
        let mut expected = original.clone();
        expected.name = "Daily review copy".into();
        expected.builtin = None;
        expected.visibility = None;
        expected.bot.pinned = false;
        expected.agent.target.placement = None;
        assert_eq!(copy, expected);

        original.agent.account = Some("claude/system".parse().unwrap());
        assert_eq!(original.duplicate(|_| false).agent.account, None);
        original.account_chosen = true;
        let copy = original.duplicate(|_| false);
        assert_eq!(copy.agent.account, original.agent.account);
        assert!(copy.account_chosen);

        original.bot.project_agnostic = true;
        let copy = original.duplicate(|_| false);
        assert_eq!(copy.agent.target.directory, PathBuf::new());
        assert_eq!(copy.agent.target.repository, PathBuf::new());
    }
}
