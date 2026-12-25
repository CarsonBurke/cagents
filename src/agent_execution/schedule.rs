//! The scheduling tools a native Claude chat uses in place of Claude Code's
//! own: `CronCreate`, `CronDelete`, `CronList` and `ScheduleWakeup`, served by
//! cagents as the `cagents` MCP server.
//!
//! The chat's provider is launched with Claude Code's scheduling tools
//! disallowed and this server configured, as `cagents --cagents-schedule-tools`
//! over stdio. The server answers each call by asking the daemon serving the
//! chat, under the session's own authority, which keeps the conversation's
//! schedule and starts its turns; see `host::schedules`. Its results read as
//! Claude Code's do, so the agent schedules as it always has, while the reader
//! can stop anything at once without a word to the agent.
//!
//! The server never starts a daemon. Whatever fails, the tool call says so to
//! the agent and the server carries on. It lives as long as its chat, which can
//! be longer than the daemon it began under: a call that the serving daemon
//! wouldn't understand is answered by that version's own server, started for
//! this one call.

use crate::{
    agent_execution::{AUTHORITY_ENV, Authority},
    chat::{Schedule, ScheduledJob, Wakeup, local_time},
    control::{ControlClient, ControlError},
    process::{CommandSpec, SystemProcessExecutor},
    serving_version,
    terminal_ipc::named::{AgentSchedule, Operation as _},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    time::{Duration, Instant},
};

/// The argument that runs [`entry`]. It stays valid for good, and so does what
/// another version's server relies on: a `tools/call` is answered in one line
/// though nothing came before it, and the server ends with its input. See
/// [`crate::serving_version`].
pub const TOOLS_ARG: &str = "--cagents-schedule-tools";
/// The MCP server's name, which prefixes the tools' names as the agent sees
/// them: `mcp__cagents__CronCreate`.
pub const SERVER: &str = "cagents";
/// Claude Code's scheduling tools, which a chat that schedules through
/// cagents is launched without, and the names of the tools that replace them.
pub const TOOLS: [&str; 4] = [CREATE, DELETE, LIST, WAKEUP];

const CREATE: &str = "CronCreate";
const DELETE: &str = "CronDelete";
const LIST: &str = "CronList";
const WAKEUP: &str = "ScheduleWakeup";

/// The most jobs a conversation may have scheduled at once.
pub const MAX_JOBS: usize = 50;
/// The longest prompt a job or wakeup may carry, in bytes.
pub const MAX_PROMPT_BYTES: usize = 16 * 1024;
/// The longest reason a wakeup may give, in bytes.
pub const MAX_REASON_BYTES: usize = 1024;
/// How soon and how late a wakeup may be set, in seconds from now.
pub const WAKEUP_SECONDS: std::ops::RangeInclusive<u64> = 60..=3600;
/// How long a recurring job repeats before it ends by itself.
pub const RECURRING_LIFETIME_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// How long one call waits for the daemon, connecting included.
const CALL_WAIT: Duration = Duration::from_secs(15);
/// How long another version's server has for a call in all, a little more than
/// it waits itself.
const HANDED_ON_WAIT: Duration = Duration::from_secs(18);
/// The longest line the server reads from Claude Code.
const MAX_LINE_BYTES: u64 = 1024 * 1024;

/// `name` as the agent calls it: the tool of this server's that stands for
/// one of Claude Code's.
pub fn qualified(name: &str) -> String {
    format!("mcp__{SERVER}__{name}")
}

/// The provider's own name for a call to one of these tools, which the
/// transcript shows as it showed Claude Code's: `mcp__cagents__CronCreate`
/// reads `CronCreate`. Any other name is itself.
pub fn native_name(name: &str) -> &str {
    name.strip_prefix("mcp__")
        .and_then(|rest| rest.strip_prefix(SERVER))
        .and_then(|rest| rest.strip_prefix("__"))
        .and_then(|tool| TOOLS.iter().find(|known| **known == tool))
        .copied()
        .unwrap_or(name)
}

/// What a scheduling tool asks of the conversation's schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Schedules `prompt` on `cron`, a five-field expression in local time,
    /// to run every time it matches or, unless `recurring`, once.
    Create {
        cron: String,
        prompt: String,
        recurring: bool,
    },
    /// Cancels the job with this ID.
    Delete { id: String },
    /// Lists what is scheduled.
    List,
    /// Sets the loop's wakeup `seconds` from now, in [`WAKEUP_SECONDS`],
    /// replacing any it had.
    Wakeup {
        seconds: u64,
        reason: String,
        prompt: String,
    },
    /// Ends the loop: cancels its wakeup, if it has one.
    StopWakeup,
}

/// What a [`Request`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Created(ScheduledJob),
    Deleted {
        id: String,
    },
    Listed(Schedule),
    /// The wakeup as set, and the delay the agent asked for, which differs
    /// from the one used when it was out of bounds.
    Woken {
        wakeup: Wakeup,
        requested: u64,
    },
    /// Whether a wakeup was pending to cancel.
    WakeupStopped {
        pending: bool,
    },
}

impl Outcome {
    /// The tool's result as the agent reads it, worded as Claude Code words
    /// its own, with times on the agent's clock.
    pub fn text(&self, now: u64) -> String {
        match self {
            Self::Created(job) => {
                let next = job
                    .next_at
                    .map_or_else(|| "unknown".to_owned(), |at| clock(at, false));
                let kept = "Kept by cagents for this conversation, including across restarts of \
                            its agent";
                if job.recurring {
                    format!(
                        "Scheduled recurring job {} ({}). Next run: {next}. {kept}. Auto-expires \
                         after 7 days. Use {} to cancel sooner.",
                        job.id,
                        job.description,
                        qualified(DELETE)
                    )
                } else {
                    format!(
                        "Scheduled one-shot task {} ({}). Next run: {next}. {kept}. It will fire \
                         once then auto-delete; if the conversation is busy then, it fires as \
                         soon as it can.",
                        job.id, job.description
                    )
                }
            }
            Self::Deleted { id } => format!("Cancelled job {id}."),
            Self::Listed(schedule) => {
                let mut lines: Vec<String> = schedule
                    .pending_jobs(now)
                    .map(|job| {
                        let prompt: String = job.prompt.chars().take(80).collect();
                        let next = job
                            .next_at
                            .map_or_else(|| "unknown".to_owned(), |at| clock(at, false));
                        let when = if job.missed {
                            format!(
                                "missed at {next} while the agent had exited, waits for the user"
                            )
                        } else {
                            format!("next run {next}")
                        };
                        format!(
                            "{} — {} ({}), {when}: {prompt}",
                            job.id,
                            job.description,
                            if job.recurring {
                                "recurring"
                            } else {
                                "one-shot"
                            },
                        )
                    })
                    .collect();
                if let Some(wakeup) = schedule.pending_wakeup(now) {
                    let missed = if wakeup.missed {
                        " (missed while the agent had exited, waits for the user)"
                    } else {
                        ""
                    };
                    lines.push(format!(
                        "Loop wakeup at {}{missed}: {}",
                        clock(wakeup.at, true),
                        wakeup.reason
                    ));
                }
                if lines.is_empty() {
                    "No scheduled jobs.".into()
                } else {
                    lines.join("\n")
                }
            }
            Self::Woken { wakeup, requested } => {
                let seconds = wakeup.at.saturating_sub(now).div_ceil(1000);
                let clamped = if WAKEUP_SECONDS.contains(requested) {
                    String::new()
                } else {
                    format!(
                        " (clamped to {}s from your requested value)",
                        (*requested).clamp(*WAKEUP_SECONDS.start(), *WAKEUP_SECONDS.end())
                    )
                };
                format!(
                    "Next wakeup scheduled for {} (in {seconds}s){clamped}. If you owe the user \
                     a status update this tick, write it now as ordinary response text; then end \
                     the turn — the harness re-invokes you when the wakeup fires or a \
                     task-notification arrives.",
                    clock(wakeup.at, true)
                )
            }
            Self::WakeupStopped { pending: true } => {
                "Loop stopped — no further wakeups scheduled. Then write the loop's outcome for \
                 the user as ordinary visible response text — and end the turn."
                    .into()
            }
            Self::WakeupStopped { pending: false } => format!(
                "Loop stopped — any dynamic loop in this session is ended; there was no pending \
                 wakeup to cancel. If you are running a fixed-interval /loop (a recurring cron), \
                 it is NOT stopped by this call — cancel it with {}.",
                qualified(DELETE)
            ),
        }
    }
}

/// `at`, Unix milliseconds, on this process's local clock: `2026-12-11
/// 09:07`, or with `seconds` only the time of day, `09:07:30`.
fn clock(at: u64, seconds: bool) -> String {
    let Some(time) = local_time(i64::try_from(at / 1000).unwrap_or(i64::MAX)) else {
        return format!("{at} ms after the Unix epoch");
    };
    if seconds {
        format!("{}:{:02}", time.clock(), at / 1000 % 60)
    } else {
        format!(
            "{}-{:02}-{:02} {} local time",
            time.year + 1900,
            time.month + 1,
            time.day,
            time.clock()
        )
    }
}

/// The tools as `tools/list` describes them.
fn tools() -> Value {
    // Each tool loads with the conversation, as Claude Code's own do, rather
    // than waiting to be searched for.
    let meta = json!({ "anthropic/alwaysLoad": true });
    const LATE: &str = "A run that can't start on time, because the conversation is busy or \
                        cagents is restarting its agent, starts as soon as it can, with a note \
                        after its prompt saying when it was due. Don't copy that note into \
                        anything you schedule. A run that came due after the agent exited waits \
                        for the user to run or discard it.";
    json!([
        {
            "name": CREATE,
            "description": format!(
                "Schedule a prompt to run in this conversation at a future time, as a new \
                 message once the agent is idle. Use for both recurring schedules and one-shot \
                 reminders.\n\
                 Uses a standard 5-field cron expression in the user's local timezone: minute \
                 hour day-of-month month day-of-week. \"0 9 * * *\" means 9am local; no \
                 timezone conversion is needed.\n\
                 ## One-shot tasks (recurring: false)\n\
                 For \"remind me at X\" or \"at <time>, do Y\": the task runs once, then is \
                 deleted. Pin minute, hour, day-of-month and month to specific values, such as \
                 \"30 14 <today_dom> <today_month> *\" for 2:30pm today.\n\
                 ## Recurring jobs (recurring: true, the default)\n\
                 For \"every N minutes\", \"every hour\" or \"weekdays at 9am\": \"*/5 * * * *\", \
                 \"7 * * * *\", \"3 9 * * 1-5\".\n\
                 ## Avoid the :00 and :30 minute marks when the request allows it\n\
                 When the user's time is approximate, pick a minute that is not 0 or 30, such as \
                 \"57 8 * * *\" for \"every morning around 9\" or \"7 * * * *\" for \"hourly\". \
                 Use 0 or 30 only when the user names that exact time.\n\
                 ## How jobs run\n\
                 Jobs run only while the conversation is idle, never in the middle of a turn. \
                 cagents keeps them for this conversation, including across restarts of its \
                 agent, and the user can see and stop them at any time. Recurring jobs end by \
                 themselves after 7 days; tell the user about this limit when you schedule one. \
                 At most {MAX_JOBS} jobs may be scheduled at once.\n\
                 {LATE}\n\
                 The prompt runs as written, as a new user message: give the instructions to \
                 carry out each time in plain words, or a slash command such as the /loop input \
                 you were given. Returns a job ID you can pass to {}.",
                qualified(DELETE)
            ),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cron": {
                        "type": "string",
                        "description": "Standard 5-field cron expression in local time: \"M H DoM Mon DoW\", such as \"*/5 * * * *\" for every 5 minutes or \"30 14 28 2 *\" for Feb 28 at 2:30pm local, once."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The prompt to run each time the job fires."
                    },
                    "recurring": {
                        "type": "boolean",
                        "description": "true (the default) to run every time the expression matches, until deleted or 7 days have passed. false to run once at the next match, then delete the job; use it for \"remind me at X\" requests with pinned minute, hour, day and month."
                    }
                },
                "required": ["cron", "prompt"],
                "additionalProperties": false
            },
            "_meta": meta,
        },
        {
            "name": DELETE,
            "description": format!("Cancel a job previously scheduled with {}.", qualified(CREATE)),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": format!("Job ID returned by {}.", qualified(CREATE))
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            },
            "_meta": meta,
        },
        {
            "name": LIST,
            "description": format!(
                "List the jobs scheduled in this conversation with {}, and the loop's pending \
                 wakeup, if any.",
                qualified(CREATE)
            ),
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "_meta": meta,
        },
        {
            "name": WAKEUP,
            "description": format!("Schedule when to resume work in /loop dynamic mode (always pass \
                 the `prompt` argument unless stopping). Call it before ending the turn to keep \
                 the loop alive; call it with `stop: true` to end the loop at once. Setting a \
                 wakeup replaces the one pending.\n\
                 ## Picking delaySeconds\n\
                 Requests are cached for about 5 minutes, so sleeping past 300 seconds means the \
                 next wakeup reads the whole conversation uncached, which is slower and more \
                 expensive.\n\
                 - Under 5 minutes (60s to 270s): the cache stays warm. Right for actively \
                 polling external state you can't be notified about, such as a CI run or a \
                 deploy.\n\
                 - 5 minutes to 1 hour (300s to 3600s): pays the cache miss. Right when there is \
                 no point checking sooner, or as the long fallback heartbeat when something else \
                 is the primary wake signal.\n\
                 Don't pick 300s: either drop to 270s or commit to 1200s or more. For idle ticks \
                 with no specific signal to watch, default to 1200s to 1800s. Think about what \
                 you are waiting for: a CI run that takes about 8 minutes deserves two checks \
                 of about 270s, not eight of 60s.\n\
                 The delay is clamped to [60, 3600], so you don't need to clamp it yourself. The \
                 wakeup runs only while the conversation is idle, and the user can see and stop \
                 it at any time.\n\
                 {LATE}"),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "delaySeconds": {
                        "type": "number",
                        "description": "Seconds from now to wake up. Clamped to [60, 3600]. Required unless `stop` is true."
                    },
                    "reason": {
                        "type": "string",
                        "description": "One short, specific sentence explaining the chosen delay, which is shown to the user. Required unless `stop` is true."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The /loop input to run on wakeup. Pass the same /loop input verbatim each turn, without any note cagents added saying a run was late, so the next wakeup re-enters the skill and continues the loop. For an autonomous /loop with no user prompt, pass `/loop` itself. Required unless `stop` is true."
                    },
                    "stop": {
                        "type": "boolean",
                        "description": "Set to true to end the dynamic loop at once instead of scheduling another wakeup. All other fields are then ignored and no further wakeups run."
                    },
                    "noop": {
                        "type": "boolean",
                        "description": "true when nothing changed this tick (you checked and there is nothing to report); false when something happened worth keeping."
                    }
                },
                "additionalProperties": false
            },
            "_meta": meta,
        },
    ])
}

/// A call's arguments as a [`Request`], or why they make none.
fn request(name: &str, arguments: &Value) -> Result<Request, String> {
    let text = |key: &str| arguments[key].as_str().map(str::trim).unwrap_or_default();
    let prompt = |key: &str| -> Result<String, String> {
        let prompt = text(key);
        if prompt.is_empty() {
            return Err(format!("`{key}` is required."));
        }
        if crate::chat::schedule::autonomous(prompt) {
            // Only Claude Code's own scheduler knows what it stands for.
            return Err(format!(
                "cagents runs the prompt as a new user message and can't expand `{prompt}`. \
                 Pass the instructions to carry out instead, in plain words or as the /loop \
                 input you were given, such as `/loop` for an autonomous loop."
            ));
        }
        Ok(prompt.to_owned())
    };
    match name {
        CREATE => Ok(Request::Create {
            cron: text("cron").to_owned(),
            prompt: prompt("prompt")?,
            recurring: arguments["recurring"].as_bool().unwrap_or(true),
        }),
        DELETE => Ok(Request::Delete {
            id: text("id").to_owned(),
        }),
        LIST => Ok(Request::List),
        WAKEUP if arguments["stop"].as_bool() == Some(true) => Ok(Request::StopWakeup),
        WAKEUP => {
            let seconds = arguments["delaySeconds"]
                .as_f64()
                .filter(|seconds| seconds.is_finite())
                .ok_or("`delaySeconds` and `reason` are required when `stop` is not true.")?;
            let reason = text("reason");
            if reason.is_empty() {
                return Err(
                    "`delaySeconds` and `reason` are required when `stop` is not true.".into(),
                );
            }
            if text("prompt").is_empty() {
                return Err("`prompt` is required when `stop` is not true.".into());
            }
            Ok(Request::Wakeup {
                seconds: seconds.max(0.0).round() as u64,
                reason: reason.to_owned(),
                prompt: prompt("prompt")?,
            })
        }
        _ => Err(format!("Unknown tool {name}.")),
    }
}

/// Asks the serving daemon to carry out `request` for this session.
fn call(request: Request) -> Result<Outcome, String> {
    let authority = Authority::from_environment();
    if std::env::var_os(AUTHORITY_ENV).is_none() {
        return Err("Scheduling works only in a cagents chat.".into());
    }
    let deadline = Instant::now() + CALL_WAIT;
    let unreachable = |error: ControlError| format!("cagents could not be reached: {error}");
    let socket = crate::terminal_ipc::local_daemon_socket_path()
        .map_err(|error| format!("cagents could not be reached: {error}"))?;
    // The daemon may be replaced under the chat, which goes on.
    let mut client =
        ControlClient::connect_through_takeover(&socket, Some(deadline)).map_err(unreachable)?;
    if !client.supports(AgentSchedule::CAPABILITY) {
        return Err("The cagents serving this chat can't schedule; update cagents.".into());
    }
    match client.request_named_until(AgentSchedule { authority, request }, deadline) {
        Ok(Some(outcome)) => Ok(outcome),
        Ok(None) => Err("The cagents serving this chat can't schedule; update cagents.".into()),
        Err(error) => Err(unanswered(error)),
    }
}

/// Why a call has no outcome. An agent told only that it failed would schedule
/// the same thing twice.
fn unanswered(error: ControlError) -> String {
    match error {
        ControlError::Remote { message, .. } => message,
        error if error.may_have_been_carried_out() => format!(
            "cagents went away before it answered, so this may have been done. \
             Look with {LIST} before you call it again. ({error})"
        ),
        error => format!("cagents could not be reached: {error}"),
    }
}

/// The result of the call `params` describes.
fn tool_call(params: &Value) -> Value {
    let name = params["name"].as_str().unwrap_or_default();
    let empty = json!({});
    let arguments = params.get("arguments").unwrap_or(&empty);
    let result = request(name, arguments).and_then(call).map(|outcome| {
        let now = crate::chat::now_ms().unwrap_or_default();
        outcome.text(now)
    });
    tool_result(result)
}

/// Text only: Claude Code shows the model a structured result in place of the
/// text.
fn tool_result(result: Result<String, String>) -> Value {
    let (text, failed) = match result {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": failed,
    })
}

/// The answer that the tool server of `cli`, another version's, has for
/// `message`.
fn handed_on(cli: &Path, message: &Value) -> Result<Value, String> {
    let output = SystemProcessExecutor
        .execute_here(
            &CommandSpec::new(cli)
                .arg(TOOLS_ARG)
                .stdin(format!("{message}\n"))
                .timeout(HANDED_ON_WAIT),
        )
        .map_err(|failure| format!("cagents could not be reached: {}", failure.message))?;
    serde_json::from_slice::<Value>(&output.stdout)
        .ok()
        .filter(|reply| reply["id"] == message["id"])
        .ok_or_else(|| "cagents gave no answer to this call.".into())
}

/// The answer to one JSON-RPC message, if it wants one.
fn answer(message: &Value) -> Option<Value> {
    let id = message.get("id")?.clone();
    let method = message["method"].as_str().unwrap_or_default();
    let result = match method {
        "initialize" => json!({
            "protocolVersion": message["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER, "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => match serving_version::cli(serving_version::WAIT) {
            Some(cli) => match handed_on(&cli, message) {
                Ok(reply) => return Some(reply),
                Err(error) => tool_result(Err(error)),
            },
            None => tool_call(&message["params"]),
        },
        _ => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") },
            }));
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Serve the tools over stdio when this process was started as their
/// server, and say whether it was.
pub fn entry() -> bool {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().as_deref() != Some(std::ffi::OsStr::new(TOOLS_ARG)) {
        return false;
    }
    serve(io::stdin().lock(), io::stdout().lock());
    true
}

fn serve(mut input: impl BufRead, mut output: impl Write) {
    let mut line = Vec::new();
    loop {
        line.clear();
        match <&mut _ as io::Read>::take(&mut input, MAX_LINE_BYTES).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if line.last() != Some(&b'\n') && line.len() as u64 >= MAX_LINE_BYTES {
            // Discard the rest of an oversized message without keeping it.
            if !discard_line(&mut input) {
                return;
            }
            let reply = json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32600, "message": "Message too large" },
            });
            if serde_json::to_writer(&mut output, &reply).is_err()
                || output.write_all(b"\n").is_err()
                || output.flush().is_err()
            {
                return;
            }
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Ok(message) => answer(&message),
            Err(_) if line.iter().all(u8::is_ascii_whitespace) => None,
            Err(_) => Some(json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "Parse error" },
            })),
        };
        if let Some(reply) = reply
            && (serde_json::to_writer(&mut output, &reply).is_err()
                || output.write_all(b"\n").is_err()
                || output.flush().is_err())
        {
            return;
        }
    }
}

/// Reads past the end of the current line. Returns false at the end of
/// `input` or on an error.
fn discard_line(input: &mut impl BufRead) -> bool {
    loop {
        let (found, used) = match input.fill_buf() {
            Ok([]) | Err(_) => return false,
            Ok(buffer) => match buffer.iter().position(|byte| *byte == b'\n') {
                Some(end) => (true, end + 1),
                None => (false, buffer.len()),
            },
        };
        input.consume(used);
        if found {
            return true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(messages: &[Value]) -> Vec<Value> {
        let input: String = messages
            .iter()
            .map(|message| format!("{message}\n"))
            .collect();
        let mut output = Vec::new();
        serve(input.as_bytes(), &mut output);
        output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[test]
    fn an_agent_is_told_that_a_call_may_have_been_carried_out() {
        let lost = unanswered(ControlError::Unacknowledged(Box::new(
            ControlError::ConnectionClosed,
        )));
        assert!(lost.contains("may have been done"), "{lost}");
        assert!(lost.contains(LIST), "{lost}");
        let unreached = unanswered(ControlError::Connect(
            io::ErrorKind::ConnectionRefused.into(),
        ));
        assert!(unreached.starts_with("cagents could not be reached"));
    }

    #[test]
    fn the_server_lists_claude_codes_scheduling_tools_and_answers_only_requests() {
        let replies = exchange(&[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"ping"}),
            json!({"jsonrpc":"2.0","id":4,"method":"resources/list"}),
        ]);
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(replies[0]["result"]["serverInfo"]["name"], SERVER);
        let names: Vec<&str> = replies[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, TOOLS);
        for tool in replies[1]["result"]["tools"].as_array().unwrap() {
            assert_eq!(tool["_meta"]["anthropic/alwaysLoad"], true);
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        assert_eq!(replies[2]["result"], json!({}));
        assert_eq!(replies[3]["error"]["code"], -32601);
    }

    /// What another version's server hands on, and reads back.
    #[test]
    fn a_call_that_nothing_came_before_is_answered_in_one_line() {
        let replies = exchange(&[
            json!({"jsonrpc":"2.0","id":"a","method":"tools/call","params":{"name":"Unknown"}}),
        ]);
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0]["id"], "a");
        assert_eq!(replies[0]["result"]["isError"], true);
    }

    #[test]
    fn an_oversized_message_is_refused_and_the_next_answered() {
        let oversized = format!("\"{}\"\n", "x".repeat(MAX_LINE_BYTES as usize + 10));
        let input = format!(
            "{oversized}{}\n",
            json!({"jsonrpc":"2.0","id":7,"method":"ping"})
        );
        let mut output = Vec::new();
        serve(
            std::io::BufReader::with_capacity(64, input.as_bytes()),
            &mut output,
        );
        let replies: Vec<Value> = output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["error"]["code"], -32600);
        assert_eq!(replies[1]["id"], 7);
    }

    #[test]
    fn arguments_become_requests_as_claude_codes_tools_take_them() {
        assert_eq!(
            request(CREATE, &json!({"cron":" */5 * * * * ","prompt":"check CI"})),
            Ok(Request::Create {
                cron: "*/5 * * * *".into(),
                prompt: "check CI".into(),
                recurring: true,
            })
        );
        assert_eq!(
            request(
                WAKEUP,
                &json!({"delaySeconds":270.4,"reason":"CI","prompt":"/loop watch CI","noop":true})
            ),
            Ok(Request::Wakeup {
                seconds: 270,
                reason: "CI".into(),
                prompt: "/loop watch CI".into(),
            })
        );
        assert_eq!(
            request(WAKEUP, &json!({"stop":true,"prompt":"ignored"})),
            Ok(Request::StopWakeup)
        );
        assert_eq!(
            request(WAKEUP, &json!({"reason":"CI","prompt":"x"})),
            Err("`delaySeconds` and `reason` are required when `stop` is not true.".into())
        );
        assert_eq!(
            request(WAKEUP, &json!({"delaySeconds":60,"reason":"CI"})),
            Err("`prompt` is required when `stop` is not true.".into())
        );
        assert!(request(CREATE, &json!({"cron":"* * * * *","prompt":"  "})).is_err());
        // Only Claude Code's own scheduler expands its placeholders.
        let refused = request(
            WAKEUP,
            &json!({"delaySeconds":60,"reason":"CI","prompt":"<<autonomous-loop-dynamic>>"}),
        )
        .unwrap_err();
        assert!(refused.contains("`/loop`"), "{refused}");
    }

    #[test]
    fn results_read_as_claude_codes_do() {
        let job = ScheduledJob {
            id: "4cdd16d5".into(),
            cron: "*/10 * * * *".into(),
            description: "Every 10 minutes".into(),
            prompt: "check CI".into(),
            recurring: true,
            next_at: Some(600_000),
            ..Default::default()
        };
        let created = Outcome::Created(job.clone()).text(0);
        assert!(
            created.starts_with("Scheduled recurring job 4cdd16d5 (Every 10 minutes). Next run: "),
            "{created}"
        );
        assert!(created.ends_with("Use mcp__cagents__CronDelete to cancel sooner."));
        let once = Outcome::Created(ScheduledJob {
            recurring: false,
            ..job.clone()
        })
        .text(0);
        assert!(
            once.starts_with("Scheduled one-shot task 4cdd16d5"),
            "{once}"
        );
        assert!(once.ends_with(
            "It will fire once then auto-delete; if the conversation is busy then, it fires as \
             soon as it can."
        ));
        assert_eq!(
            Outcome::Deleted {
                id: "4cdd16d5".into()
            }
            .text(0),
            "Cancelled job 4cdd16d5."
        );
        assert_eq!(
            Outcome::Listed(Schedule::default()).text(0),
            "No scheduled jobs."
        );
        let listed = Outcome::Listed(Schedule {
            jobs: vec![job.clone()],
            wakeup: None,
            ..Default::default()
        })
        .text(0);
        assert!(
            listed.starts_with("4cdd16d5 — Every 10 minutes (recurring), next run "),
            "{listed}"
        );
        assert!(listed.ends_with(": check CI"));
        // What came due after the agent exited says it waits for the user.
        let missed = Outcome::Listed(Schedule {
            jobs: vec![ScheduledJob {
                recurring: false,
                missed: true,
                ..job.clone()
            }],
            wakeup: Some(Wakeup {
                at: 0,
                reason: "watching CI".into(),
                missed: true,
                ..Default::default()
            }),
            kept: true,
            ..Default::default()
        })
        .text(0);
        assert!(
            missed.contains(&format!(
                "(one-shot), missed at {} while the agent had exited, waits for the user: check CI",
                clock(600_000, false)
            )),
            "{missed}"
        );
        assert!(
            missed.contains("(missed while the agent had exited, waits for the user): watching CI"),
            "{missed}"
        );
        let woken = Outcome::Woken {
            wakeup: Wakeup {
                at: 3_600_000,
                ..Default::default()
            },
            requested: 7200,
        }
        .text(0);
        assert!(
            woken.contains("(in 3600s) (clamped to 3600s from your requested value)"),
            "{woken}"
        );
        assert!(
            Outcome::WakeupStopped { pending: false }
                .text(0)
                .contains("cancel it with mcp__cagents__CronDelete")
        );
    }

    #[test]
    fn a_call_to_a_scheduling_tool_reads_as_claude_codes_own() {
        for tool in TOOLS {
            assert_eq!(native_name(&qualified(tool)), tool);
        }
        for name in [
            "Read",
            "mcp__cagents__Other",
            "mcp__linear__CronCreate",
            "CronCreate",
        ] {
            assert_eq!(native_name(name), name);
        }
    }
}
