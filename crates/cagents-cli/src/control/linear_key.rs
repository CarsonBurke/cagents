//! `cagents linear key`: the Linear API key in the desktop keyring. The key is
//! never an argument, printed or logged.
use super::*;
use cagents::linear::credentials::{self, Secret};
use std::{
    io::{BufRead, IsTerminal},
    os::fd::AsRawFd,
};

/// Longer than any key; what is read beyond it can't be one.
const MAX_INPUT: u64 = 8 * 1024;

pub(super) fn execute(
    command: &KeyCommand,
    workspace: Option<&str>,
) -> Result<CommandOutput, AppError> {
    // Refuses a name no key can be saved under before asking for one.
    let variable = linear::api::workspace_variable(workspace).map_err(convert)?;
    let named = workspace.map_or_else(String::new, |name| format!(" for {name}"));
    // This shell's own key goes on being used, whatever is saved.
    let overridden = std::env::var_os(&variable).is_some();
    let note = if overridden {
        format!("\n{variable} is set here and is used first.")
    } else {
        String::new()
    };
    let (command, data, human) = match command {
        KeyCommand::Set => {
            // Finds a keyring that can't be used before the key is typed.
            credentials::get(workspace).map_err(convert)?;
            let key = read_key(&named)?;
            let client = Client::from_key(key.0.clone()).map_err(convert)?;
            // A key Linear refuses would otherwise fail in every session.
            let viewer = client
                .request(
                    "query { viewer { name organization { name } } }",
                    json!({}),
                    false,
                )
                .map_err(convert)?;
            credentials::store(workspace, &key).map_err(convert)?;
            let person = viewer["viewer"]["name"].as_str();
            let organization = viewer["viewer"]["organization"]["name"].as_str();
            let belongs = match (person, organization) {
                (Some(person), Some(organization)) => format!(
                    ": {} in {}",
                    super::super::format::visible(person),
                    super::super::format::visible(organization)
                ),
                _ => String::new(),
            };
            (
                "linear.key.set",
                json!({
                    "workspace": workspace,
                    "user": person,
                    "organization": organization,
                    "overridden_by": overridden.then_some(&variable),
                }),
                format!("Saved the Linear key{named}{belongs}.{note}"),
            )
        }
        KeyCommand::Remove => {
            let saved = credentials::get(workspace).map_err(convert)?.is_some();
            if saved {
                credentials::remove(workspace).map_err(convert)?;
            }
            (
                "linear.key.remove",
                json!({
                    "workspace": workspace,
                    "removed": saved,
                    "overridden_by": overridden.then_some(&variable),
                }),
                if saved {
                    format!("Removed the saved Linear key{named}.{note}")
                } else {
                    format!("No Linear key is saved{named}.{note}")
                },
            )
        }
    };
    Ok(CommandOutput {
        command,
        data,
        human,
    })
}

/// Why an agent can't change the key every session uses, unless the daemon says
/// it has Full approvals.
pub(in crate::control) fn hosted_refusal(command: &LinearCommand) -> Option<AppError> {
    let Operation::Key { command } = &command.command else {
        return None;
    };
    let run = match command {
        KeyCommand::Set => "cagents linear key set",
        KeyCommand::Remove => "cagents linear key remove",
    };
    Some(AppError::new(
        "permission_denied",
        format!(
            "Only the person, or an agent with Full approvals on this computer, can change the saved Linear key. Ask the person to run `{run}` in their own terminal. Don't ask for the key in a conversation"
        ),
    ))
}

/// The key typed at the terminal, unseen, or the first line of what is piped in.
fn read_key(named: &str) -> Result<Secret, AppError> {
    let stdin = std::io::stdin();
    let hidden = if stdin.is_terminal() {
        eprint!(
            "Linear API key{named}, from Security & access in Linear's settings (Enter alone cancels): "
        );
        Some(Hidden::new(stdin.as_raw_fd())?)
    } else {
        None
    };
    let mut line = String::new();
    let read = stdin.lock().take(MAX_INPUT).read_line(&mut line);
    if hidden.is_some() {
        drop(hidden);
        eprintln!();
    }
    read.map_err(|error| AppError::new("linear_input", error))?;
    let key = Secret(line.trim().to_owned());
    if key.0.is_empty() {
        return Err(self::error("No key was given"));
    }
    Ok(key)
}

/// Keeps what is typed off the screen until dropped. Ctrl+C is held back with
/// it, as getpass does, so it can't leave the shell without echo.
struct Hidden {
    descriptor: i32,
    before: libc::termios,
}
impl Hidden {
    fn new(descriptor: i32) -> Result<Self, AppError> {
        let failed = || AppError::new("linear_input", std::io::Error::last_os_error());
        // SAFETY: termios is plain data, which tcgetattr fills in.
        let mut before = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: standard input outlives this, and `before` is a valid termios.
        if unsafe { libc::tcgetattr(descriptor, &raw mut before) } != 0 {
            return Err(failed());
        }
        let mut quiet = before;
        quiet.c_lflag &= !(libc::ECHO | libc::ISIG);
        // SAFETY: as above; what was typed ahead, and shown, is discarded.
        if unsafe { libc::tcsetattr(descriptor, libc::TCSAFLUSH, &raw const quiet) } != 0 {
            return Err(failed());
        }
        Ok(Self { descriptor, before })
    }
}
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: restores the attributes read from the same descriptor.
        unsafe { libc::tcsetattr(self.descriptor, libc::TCSAFLUSH, &raw const self.before) };
    }
}
