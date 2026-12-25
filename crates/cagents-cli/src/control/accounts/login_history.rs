use std::fmt::Write;

use cagents::account::{
    UsageSource,
    login_activity::ProcessKind,
    login_history::{self, AccountHistory, Change},
    reference::AccountRef,
};

use super::{AppError, CommandOutput, json};

pub(in crate::control) fn execute(account: Option<AccountRef>) -> Result<CommandOutput, AppError> {
    let account = super::reference::resolve_optional(account, None)?;
    let history = login_history::read_installation(account.as_ref())
        .map_err(|error| AppError::new("account_login_history", error))?;
    Ok(CommandOutput {
        command: "account.login_history",
        human: human(&history),
        data: json!({ "accounts": history }),
    })
}

fn human(history: &[AccountHistory]) -> String {
    if history.is_empty() {
        return "No sign-in changes have been recorded.".into();
    }
    let mut text = String::new();
    for history in history {
        let _ = writeln!(text, "{}", history.account.as_str());
        for event in &history.events {
            let time = timestamp(event.observed_at_ms);
            let state = match event.change {
                Change::SignInRequired => "Sign-in required",
                Change::LoginLost => "Login lost",
                Change::LoginRecovered => "Login recovered",
            };
            let source = match event.source {
                UsageSource::Live => "conversation",
                UsageSource::Probe => "account probe",
                UsageSource::Cache => "cached reading",
                UsageSource::Recorded => "provider record",
            };
            let _ = writeln!(text, "  {time}  {state} ({source})");
            if event.change == Change::LoginRecovered {
                continue;
            }
            if event.processes.is_empty() {
                let _ = writeln!(text, "    No provider processes recorded");
            }
            for process in &event.processes {
                let kind = match process.kind {
                    ProcessKind::Chat => "Chat",
                    ProcessKind::Terminal => "Terminal",
                    ProcessKind::UsageProbe => "Usage probe",
                    ProcessKind::LoginStatus => "Sign-in check",
                    ProcessKind::SignOut => "Sign-out",
                };
                let _ = writeln!(text, "    {kind}, PID {}", process.pid);
            }
            if event.omitted_processes != 0 {
                let _ = writeln!(
                    text,
                    "    {} additional processes omitted",
                    event.omitted_processes
                );
            }
        }
    }
    text
}

pub(super) fn timestamp(ms: u64) -> String {
    let seconds = i64::try_from(ms / 1_000).unwrap_or(i64::MAX);
    cagents::chat::local_time(seconds).map_or_else(
        || format!("{ms} ms since Unix epoch"),
        |time| {
            format!(
                "{:04}-{:02}-{:02} {}:{:02} local",
                time.year.saturating_add(1900),
                time.month + 1,
                time.day,
                time.clock(),
                seconds % 60,
            )
        },
    )
}
