//! Signing the GitHub CLI in from a terminal the person watches, on the
//! computer whose projects need it.

use crate::{login_script, model::LaunchRecipe};

/// Where the GitHub CLI comes from, and its updates.
pub const CLI_PAGE: &str = "https://cli.github.com";

/// Tells these terminals from any other, also for another version of cagents.
const MARK: &str = "CAGENTS_GITHUB_SIGN_IN";

/// What the terminal runs. [`login_script`] says why it holds no single quote
/// and no backslash.
const SCRIPT: &str = r#"
if ! command -v gh >/dev/null 2>&1; then
  echo "GitHub CLI is not installed. Get it from https://cli.github.com, then try again."
  exit 127
fi
exec gh auth login
"#;

/// Turns `shell`, the terminal a person would open, into one that signs the
/// GitHub CLI in. On a `remote` computer the browser to finish in is not the
/// one beside it, so the address is shown, to be opened from the terminal.
pub fn recipe(shell: LaunchRecipe, remote: bool) -> LaunchRecipe {
    let mut recipe = login_script::recipe(SCRIPT, shell);
    recipe.environment.insert(MARK.into(), "1".into());
    if remote {
        recipe
            .environment
            .insert("GH_BROWSER".into(), "echo".into());
    }
    recipe
}

/// Whether `recipe` is one of [`recipe`]'s.
pub fn signs_in(recipe: &LaunchRecipe) -> bool {
    login_script::runs_one(recipe) && recipe.environment.contains_key(MARK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal(program: &str) -> LaunchRecipe {
        LaunchRecipe {
            program: program.into(),
            arguments: Vec::new(),
            working_directory: "/".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        }
    }

    #[test]
    fn a_github_sign_in_is_told_from_every_other_terminal() {
        for shell in ["/bin/bash", "/usr/bin/nu"] {
            let here = recipe(terminal(shell), false);
            assert!(signs_in(&here), "{shell}");
            assert!(!here.environment.contains_key("GH_BROWSER"));
            let there = recipe(terminal(shell), true);
            assert!(signs_in(&there), "{shell}");
            // The far computer opens no browser of its own.
            assert_eq!(there.environment["GH_BROWSER"], "echo");
            assert!(!crate::account::login::is_sign_in(&here));
            assert_eq!(crate::account::install::installs(&here), None);
            assert_eq!(crate::clone_recipe::folder(&here), None);
            // Its screen shows a code that signs in to GitHub.
            assert!(!crate::terminal::records_output(&here));
        }
        assert!(!signs_in(&terminal("/bin/bash")));
        assert!(!signs_in(&crate::account::install::recipe(
            crate::agent::Provider::Claude,
            terminal("/bin/bash")
        )));
    }

    #[test]
    fn without_the_github_cli_it_says_where_to_get_it() {
        let empty = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", SCRIPT])
            .env_clear()
            .env("PATH", empty.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&output.stdout).contains(CLI_PAGE));
    }
}
