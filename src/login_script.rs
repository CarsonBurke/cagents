//! A script cagents runs in a terminal the person watches: by `/bin/sh`, from
//! a login shell, whose startup files know where they keep programs and how
//! they reach the network.

use crate::{account::probe::login_path::LOGIN_SESSION_ENVIRONMENT, model::LaunchRecipe};

/// What the login shell is given. It gets `script` in single quotes, so a
/// script holds none, and no backslash, which shells read differently there.
/// What varies goes in the environment, where no shell reads it as code.
pub(crate) fn arguments(script: &str) -> [String; 3] {
    debug_assert!(!script.contains(['\'', '\\']));
    [
        "-l".into(),
        "-c".into(),
        format!("exec /bin/sh -c '{script}'"),
    ]
}

/// Turns `shell`, the terminal a person would open, into one that runs
/// `script`.
pub(crate) fn recipe(script: &str, mut shell: LaunchRecipe) -> LaunchRecipe {
    if !runs_logins(&shell.program) {
        shell.program = "/bin/sh".into();
    }
    shell.arguments = arguments(script).into();
    // An ordinary terminal here isn't a login, so startup files that attach
    // `tmux` or start a compositor on one would do it now.
    shell.unset_environment.extend(
        LOGIN_SESSION_ENVIRONMENT
            .iter()
            .map(|name| (*name).to_owned()),
    );
    shell
}

/// Whether `recipe` has the shape of one made here, whatever its script.
pub(crate) fn runs_one(recipe: &LaunchRecipe) -> bool {
    recipe.arguments.len() == 3 && recipe.arguments[0] == "-l"
}

/// Whether `shell` takes [`arguments`] as they are meant.
fn runs_logins(shell: &str) -> bool {
    std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "bash" | "zsh" | "fish" | "ksh" | "dash" | "sh"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_runs_from_the_persons_own_login_shell_if_it_can() {
        for (shell, runs_in) in [
            ("/bin/bash", "/bin/bash"),
            ("/usr/bin/fish", "/usr/bin/fish"),
            ("/bin/zsh", "/bin/zsh"),
            ("/usr/bin/nu", "/bin/sh"),
        ] {
            let recipe = recipe(
                "echo \"a b\"",
                LaunchRecipe {
                    program: shell.into(),
                    arguments: Vec::new(),
                    working_directory: "/".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
            );
            assert_eq!(recipe.program, runs_in);
            assert_eq!(
                recipe.arguments,
                ["-l", "-c", "exec /bin/sh -c 'echo \"a b\"'"]
            );
            assert!(runs_one(&recipe));
            // Startup files take it for no login of the person's own.
            assert!(recipe.unset_environment.contains("SSH_TTY"));
        }
    }
}
