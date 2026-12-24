//! Installing a provider's CLI with the command its maker publishes, in a
//! terminal the person watches. The installer's exit says little: a download
//! that fails hands `sh` an empty script, which succeeds. Whether the CLI is
//! there afterwards is what decides.

use crate::{agent::Provider, model::LaunchRecipe};

/// Where a provider says how to install its CLI.
pub fn page(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "https://code.claude.com/docs/en/setup",
        Provider::Codex => "https://developers.openai.com/codex/cli/",
        Provider::Omp => "https://github.com/can1357/oh-my-pi",
        Provider::Antigravity => "https://antigravity.google/docs/cli/install",
        Provider::Muse => "https://dev.meta.ai/docs/muse-code",
    }
}

/// The command each provider publishes for installing its CLI on Linux and
/// macOS.
pub fn command(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "curl -fsSL https://claude.ai/install.sh | bash",
        Provider::Codex => "curl -fsSL https://chatgpt.com/codex/install.sh | sh",
        Provider::Omp => "curl -fsSL https://omp.sh/install | sh",
        Provider::Antigravity => "curl -fsSL https://antigravity.google/cli/install.sh | bash",
        Provider::Muse => "curl -fsSL https://dev.meta.ai/install.sh | bash",
    }
}

/// An agent by the name its maker gives it.
pub fn name(provider: Provider) -> &'static str {
    match provider {
        // Accounts calls it by its command.
        Provider::Omp => "Oh My Pi",
        provider => super::observations::cli_name(provider),
    }
}

/// What `/bin/sh` runs: the command, shown first as a person would type it.
/// It is quoted whole for the login shell, so it holds no single quote and no
/// backslash, which shells read differently.
fn script(provider: Provider) -> String {
    let (name, command, page) = (name(provider), command(provider), page(provider));
    format!(
        "echo \"Installing {name} with its maker's own command:\"; \
         echo \"  {command}\"; \
         echo \"Other ways to install it: {page}\"; \
         echo; \
         if ! command -v curl >/dev/null 2>&1; then \
         echo \"This needs curl, which is not installed. Install curl, then try again.\"; \
         exit 127; fi; \
         {command}"
    )
    .replace('\'', "\u{2019}")
}

/// Runs `/bin/sh` from a login shell, whose startup files know where the
/// person keeps programs and how they reach the network.
fn arguments(provider: Provider) -> [String; 3] {
    let script = script(provider);
    [
        "-l".into(),
        "-c".into(),
        format!("exec /bin/sh -c '{script}'"),
    ]
}

/// Whether `shell` takes [`arguments`] as they are meant.
fn runs_logins(shell: &str) -> bool {
    std::path::Path::new(shell)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| matches!(name, "bash" | "zsh" | "fish" | "ksh" | "dash" | "sh"))
}

/// Turns `shell`, the terminal a person would open, into one that installs
/// `provider`.
pub fn recipe(provider: Provider, mut shell: LaunchRecipe) -> LaunchRecipe {
    if !runs_logins(&shell.program) {
        shell.program = "/bin/sh".into();
    }
    shell.arguments = arguments(provider).into();
    // An ordinary terminal here isn't a login, so startup files that attach
    // `tmux` or start a compositor on one would do it now.
    shell.unset_environment.extend(
        super::probe::login_path::LOGIN_SESSION_ENVIRONMENT
            .iter()
            .map(|name| (*name).to_owned()),
    );
    // It would otherwise offer to start Codex there, and wait for the answer.
    if provider == Provider::Codex {
        shell
            .environment
            .insert("CODEX_NON_INTERACTIVE".into(), "1".into());
    }
    shell
}

/// The provider `recipe` installs, if it is one of [`recipe`]'s.
pub fn installs(recipe: &LaunchRecipe) -> Option<Provider> {
    // Few terminals run anything but a shell or an agent, and this is asked
    // as they are drawn.
    if recipe.arguments.len() != 3 || recipe.arguments[0] != "-l" {
        return None;
    }
    Provider::ALL
        .into_iter()
        .find(|provider| recipe.arguments == arguments(*provider))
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
    fn an_install_is_told_from_every_other_terminal() {
        for provider in Provider::ALL {
            for shell in ["/bin/bash", "/usr/bin/fish", "/bin/zsh", "/usr/bin/nu"] {
                let recipe = recipe(provider, terminal(shell));
                assert_eq!(installs(&recipe), Some(provider), "{shell}");
                assert!(!crate::account::login::is_sign_in(&recipe));
                assert!(!recipe.environment.contains_key("PATH"));
                let script = recipe.arguments.last().unwrap();
                assert!(script.contains(command(provider)));
                assert!(!script.contains('\\'));
            }
            assert!(!script(provider).contains('\''));
        }
        assert_eq!(installs(&terminal("/bin/bash")), None);
        assert_eq!(recipe(Provider::Claude, terminal("nu")).program, "/bin/sh");
    }

    /// Runs what the terminal runs, with `curl` the given script or absent.
    fn run(curl: Option<&str>) -> (Option<i32>, String) {
        let directory = tempfile::tempdir().unwrap();
        let tools = directory.path();
        let bash = ["/bin/bash", "/usr/bin/bash"]
            .into_iter()
            .find(|path| std::path::Path::new(path).exists())
            .unwrap();
        std::os::unix::fs::symlink(bash, tools.join("bash")).unwrap();
        if let Some(curl) = curl {
            // Written by another process, as a test forking beside this one
            // would hold it open for writing, and it couldn't be run.
            let written = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    r#"umask 077; printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                    "install-fixture-curl",
                ])
                .arg(tools.join("curl"))
                .arg(curl)
                .status()
                .unwrap();
            assert!(written.success());
        }
        let output = std::process::Command::new("/bin/sh")
            .args(["-c", &script(Provider::Claude)])
            .env_clear()
            .env("PATH", tools)
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
        )
    }

    #[test]
    fn the_command_is_shown_and_a_missing_curl_is_named() {
        let (code, said) = run(Some("#!/bin/sh\necho 'echo installed here'\n"));
        assert_eq!(code, Some(0));
        assert!(said.contains(command(Provider::Claude)), "{said}");
        assert!(said.ends_with("installed here\n"), "{said}");

        let (code, said) = run(None);
        assert_eq!(code, Some(127));
        assert!(said.contains("Install curl, then try again."), "{said}");
    }
}
