//! Installing a provider's CLI with the command its maker publishes, in a
//! terminal the person watches. The installer's exit says little: a download
//! that fails hands `sh` an empty script, which succeeds. Whether the CLI is
//! there afterwards is what decides.

use crate::{agent::Provider, login_script, model::LaunchRecipe};

/// Where a provider says how to install its CLI.
pub fn page(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "https://code.claude.com/docs/en/setup",
        Provider::Codex => "https://developers.openai.com/codex/cli/",
        Provider::Omp => "https://github.com/can1357/oh-my-pi",
        Provider::Antigravity => "https://antigravity.google/docs/cli/install",
        Provider::Muse => "https://dev.meta.ai/docs/muse-code",
        Provider::OpenCode => "https://opencode.ai/docs",
        Provider::Vibe => "https://docs.mistral.ai/vibe/code/overview",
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
        Provider::OpenCode => "curl -fsSL https://opencode.ai/install | bash",
        Provider::Vibe => "curl -LsSf https://mistral.ai/vibe/install.sh | bash",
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

/// Why no agent of `provider` starts on a computer without its CLI, and what
/// to do about it. Installing is the person's to do or to ask for, and an
/// agent may be the one reading.
#[cfg(feature = "host")]
pub fn refusal(provider: Provider) -> String {
    format!(
        "{}, so no agent was started. A person can install it under Accounts in cagents, or with `{}`; {} says more.",
        crate::new_agents::Unavailable::NotInstalled.reason(provider),
        command(provider),
        page(provider),
    )
}

/// What `/bin/sh` runs: the command, shown first as a person would type it.
/// [`login_script`] says why it holds no single quote.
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

/// Turns `shell`, the terminal a person would open, into one that installs
/// `provider`.
pub fn recipe(provider: Provider, shell: LaunchRecipe) -> LaunchRecipe {
    let mut recipe = login_script::recipe(&script(provider), shell);
    // It would otherwise offer to start Codex there, and wait for the answer.
    if provider == Provider::Codex {
        recipe
            .environment
            .insert("CODEX_NON_INTERACTIVE".into(), "1".into());
    }
    recipe
}

/// The provider `recipe` installs, if it is one of [`recipe`]'s.
pub fn installs(recipe: &LaunchRecipe) -> Option<Provider> {
    // Few terminals run anything but a shell or an agent, and this is asked
    // as they are drawn.
    if !login_script::runs_one(recipe) {
        return None;
    }
    Provider::ALL
        .into_iter()
        .find(|provider| recipe.arguments == login_script::arguments(&script(*provider)))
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
            for shell in ["/bin/bash", "/usr/bin/nu"] {
                let recipe = recipe(provider, terminal(shell));
                assert_eq!(installs(&recipe), Some(provider), "{shell}");
                assert!(!crate::account::login::is_sign_in(&recipe));
                assert!(!recipe.environment.contains_key("PATH"));
                assert!(recipe.arguments[2].contains(command(provider)));
            }
        }
        assert_eq!(installs(&terminal("/bin/bash")), None);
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
