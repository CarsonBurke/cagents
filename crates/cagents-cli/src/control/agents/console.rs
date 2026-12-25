use crate::control::{
    AppError, CommandOutput, connect_control_socket,
    format::{self, daemon_diagnostic},
    protocol_error,
};
use cagents::{
    agent_execution::{Authority, ConsoleCommand, Operation, Reply, Run, State},
    control::{ControlClient, ControlError},
    model::{AgentId, HostSessionProof},
    terminal,
};
use imara_diff::{Algorithm, Diff, InternedInput};
use serde_json::json;
use std::{
    io::{self, BufRead, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

/// Replacement views start while the daemon is restoring behind its listener.
/// Pin the same endpoint and let its handshake wait for that restore; only
/// connection setup and reads are retried, never a prompt or control command.
struct ConsoleStartup {
    deadline: Instant,
    owner: Option<(PathBuf, HostSessionProof)>,
    attempt_timeout: Duration,
}

impl ConsoleStartup {
    fn capture(socket: &Path) -> Result<Self, AppError> {
        let owner = std::env::var(cagents::agent_execution::CONSOLE_STARTUP_OWNER_ENV)
            .ok()
            .map(|value| -> Result<_, AppError> {
                let proof = serde_json::from_str(&value)
                    .map_err(|error| AppError::new("agent_console", error))?;
                let paths = cagents::daemon::RuntimePaths::discover()
                    .map_err(|error| AppError::new("agent_console", error))?;
                if paths.socket != socket {
                    return Err(AppError::new(
                        "agent_console",
                        "The console startup owner belongs to another background service",
                    ));
                }
                Ok((paths.lock, proof))
            })
            .transpose()?;
        Ok(Self {
            deadline: Instant::now() + Duration::from_secs(45),
            owner,
            attempt_timeout: Duration::from_secs(1),
        })
    }

    /// The daemon `client` reached, for as long as it runs.
    fn serving(socket: &Path, client: &ControlClient) -> Self {
        let attempt_timeout = cagents::control::io_timeout();
        Self {
            deadline: Instant::now() + attempt_timeout,
            owner: Some((
                socket.with_file_name("cagentsd.lock"),
                client.proof().clone(),
            )),
            attempt_timeout,
        }
    }

    /// A new connection after a request that ran out of time, while the same
    /// daemon still runs: a busy machine, as after an update, must not end the
    /// console. The old connection may yet carry the late reply, which would
    /// answer the wrong request. The caller decides whether to ask again.
    fn after_timeout(
        &self,
        socket: &Path,
        error: &ControlError,
    ) -> Result<Option<ControlClient>, ControlError> {
        if !cagents::control::is_timeout_error(error) || !self.pending() {
            return Ok(None);
        }
        self.connect(socket).map(Some)
    }

    fn pending(&self) -> bool {
        self.owner.as_ref().map_or_else(
            || Instant::now() < self.deadline,
            |(lock, proof)| cagents::daemon::lease_owner(lock, proof).is_ok(),
        )
    }

    fn connect(&self, socket: &Path) -> Result<ControlClient, ControlError> {
        loop {
            if !self.pending() {
                return Err(ControlError::ConnectionClosed);
            }
            let deadline = self
                .owner
                .as_ref()
                .map_or(self.deadline, |_| Instant::now() + self.attempt_timeout);
            let connected =
                connect_control_socket(socket, deadline.saturating_duration_since(Instant::now()))
                    .map_err(ControlError::Connect)
                    .and_then(|stream| ControlClient::from_stream_with_deadline(stream, deadline));
            match connected {
                Ok(client)
                    if self
                        .owner
                        .as_ref()
                        .is_some_and(|(_, proof)| client.proof() != proof) =>
                {
                    return Err(ControlError::ProofMismatch);
                }
                Err(error) if self.pending() && console_connection_transient(&error) => {
                    thread::sleep(Duration::from_millis(100));
                }
                result => return result,
            }
        }
    }
}

#[cfg(test)]
fn connect_console(socket: &Path, deadline: Instant) -> Result<ControlClient, ControlError> {
    ConsoleStartup {
        deadline,
        owner: None,
        attempt_timeout: Duration::from_secs(1),
    }
    .connect(socket)
}

fn console_connection_transient(error: &ControlError) -> bool {
    match error {
        ControlError::NotSent(error) => console_connection_transient(error),
        ControlError::ConnectionClosed | ControlError::ReplyTimeout { .. } => true,
        ControlError::Connect(error)
        | ControlError::Frame(cagents::terminal_ipc::FrameError::Io(error)) => matches!(
            error.kind(),
            io::ErrorKind::NotFound
                | io::ErrorKind::ConnectionRefused
                | io::ErrorKind::ConnectionReset
                | io::ErrorKind::BrokenPipe
                | io::ErrorKind::TimedOut
                | io::ErrorKind::WouldBlock
                | io::ErrorKind::Interrupted
        ),
        _ => false,
    }
}

pub(super) fn run(agent: AgentId) -> Result<CommandOutput, AppError> {
    let authority = Authority::from_environment();
    if authority.token().is_none() {
        return Err(AppError::new(
            "agent_console",
            "Open consoles through agent spawn --surface terminal",
        ));
    }
    let socket = terminal::ipc::daemon_socket_path().map_err(|e| AppError::new("daemon", e))?;
    let startup = ConsoleStartup::capture(&socket)?;
    if startup.owner.is_some() {
        println!("Reconnecting to the agent console…");
    }
    let mut client = startup.connect(&socket).map_err(protocol_error)?;
    let serving = ConsoleStartup::serving(&socket, &client);
    let (sender, input) = std::sync::mpsc::sync_channel(8);
    thread::Builder::new()
        .name("console-input".into())
        .spawn(move || {
            let stdin = io::stdin();
            let terminal = stdin.is_terminal();
            let mut reader = stdin.lock();
            loop {
                let line = read_line(&mut reader, terminal);
                let ended = matches!(line, Line::Ended(_));
                if sender.send(line).is_err() || ended {
                    break;
                }
            }
        })
        .map_err(|e| AppError::new("console_input", e))?;
    println!(
        "Agent console: type a prompt to send it.\n/interrupt [--including-subagents] stops the current work. /quit leaves the console; the agent keeps running.\nThis shows one line per step, without command output or tool details.\n"
    );
    let mut generation = None;
    let mut transcript = ConsoleTranscript::default();
    let mut last_run = None;
    let mut last_requests = Vec::new();
    let mut working = false;
    let mut reads = 0u32;
    let mut noted_earlier = false;
    loop {
        reads = reads.wrapping_add(1);
        match client.agent(
            authority.clone(),
            Operation::Console {
                agent,
                command: ConsoleCommand::Read {
                    after_generation: console_read_cursor(generation, working, reads),
                    after_run: last_run,
                },
            },
        ) {
            Ok(Reply::Console(Some(view))) => {
                generation = Some(view.generation);
                working = console_run_outcome(&view.run).is_none();
                let text: String = view
                    .text
                    .chars()
                    .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                    .collect();
                if view.truncated && transcript.is_empty() && !noted_earlier {
                    noted_earlier = true;
                    println!("Earlier activity is not shown here.");
                }
                print!("{}", transcript.advance(&text));
                if last_run != Some((view.run.id, view.run.revision)) {
                    if let Some(outcome) = console_run_outcome(&view.run) {
                        println!("\n{outcome}");
                        if let Some(diagnostic) = &view.run.result.diagnostic {
                            println!("{}", daemon_diagnostic(diagnostic));
                        }
                    }
                    last_run = Some((view.run.id, view.run.revision));
                }
                if view.requests != last_requests {
                    let mut asked = view
                        .requests
                        .iter()
                        .filter(|request| !last_requests.contains(*request))
                        .peekable();
                    if asked.peek().is_some() {
                        print!("{}", transcript.advance_to_question(&text));
                    }
                    for request in asked {
                        println!("\n{}", console_request(request));
                    }
                    last_requests = view.requests;
                }
                let _ = io::stdout().flush();
            }
            Ok(Reply::Console(None)) => {}
            Ok(_) => {
                return Err(AppError::new(
                    "agent_console",
                    "Unexpected console response",
                ));
            }
            Err(ControlError::Remote { message, .. })
                if generation.is_none()
                    && startup.pending()
                    && (message.contains("not attached yet")
                        || message.contains("no longer live")
                        || message.contains("paired provider console is unavailable")) => {}
            Err(error)
                if generation.is_none()
                    && startup.pending()
                    && console_connection_transient(&error) =>
            {
                client = startup.connect(&socket).map_err(protocol_error)?;
                continue;
            }
            Err(error) => match serving.after_timeout(&socket, &error) {
                Ok(Some(reconnected)) => client = reconnected,
                Ok(None) => return Err(protocol_error(error)),
                Err(error) => return Err(protocol_error(error)),
            },
        }
        match input.recv_timeout(Duration::from_millis(250)) {
            Ok(Line::Ended(None)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Ok(Line::Ended(Some(error))) => return Err(AppError::new("console_input", error)),
            Ok(Line::Cut) => eprintln!(
                "Nothing was sent: this terminal passes on at most {TERMINAL_LINE_BYTES} bytes of a line, so the end of yours may be missing. Put the prompt in a file and run `{} agent send {agent} --prompt-file FILE`.",
                format::program()
            ),
            Ok(Line::NotText) => eprintln!("Nothing was sent: that line isn't UTF-8 text."),
            Ok(Line::Text(line)) => {
                if line == "/quit" {
                    break;
                }
                if line.trim().is_empty() {
                    continue;
                }
                let command = match console_input(&line) {
                    Ok(command) => command,
                    Err(error) => {
                        eprintln!("{error}");
                        continue;
                    }
                };
                match client.agent(authority.clone(), Operation::Console { agent, command }) {
                    Ok(Reply::Accepted(_)) => println!("Prompt accepted."),
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("{}", console_refusal(&error));
                        // Never sent again: the daemon may have taken it.
                        if let Some(reconnected) = serving
                            .after_timeout(&socket, &error)
                            .map_err(protocol_error)?
                        {
                            eprintln!(
                                "It may still arrive. Look for it here before sending it again."
                            );
                            client = reconnected;
                        }
                    }
                }
                generation = None;
            }
        }
    }
    Ok(CommandOutput {
        command: "agent.console",
        data: json!({ "agent": agent, "detached": true }),
        human: "Console detached; the provider remains hosted until explicitly closed.".into(),
    })
}

/// The most a terminal passes on of one line, without its line break. What is
/// typed or pasted past it is dropped, though it may still show on screen.
const TERMINAL_LINE_BYTES: usize = if cfg!(target_os = "linux") {
    4095
} else {
    1023
};

/// What came of reading a line of the console's input.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Text(String),
    /// As long as a terminal's line can be, so its end may be missing.
    Cut,
    /// Not UTF-8.
    NotText,
    /// No more is read, for this reason if the input didn't just end.
    Ended(Option<String>),
}

/// The next line of `reader`, which is a `terminal` or not.
fn read_line(reader: &mut impl BufRead, terminal: bool) -> Line {
    use cagents::agent_execution::MAX_PROMPT_BYTES;
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take((MAX_PROMPT_BYTES + 1) as u64)
        .read_until(b'\n', &mut line);
    if !matches!(read, Ok(1..)) {
        return Line::Ended(None);
    }
    if line.len() > MAX_PROMPT_BYTES {
        return Line::Ended(Some("Input exceeds the prompt limit".to_owned()));
    }
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    // Before anything else: the cut can fall inside a character.
    if terminal && line.len() >= TERMINAL_LINE_BYTES {
        return Line::Cut;
    }
    match String::from_utf8(line) {
        Ok(mut line) => {
            line.truncate(line.trim_end_matches('\r').len());
            Line::Text(line)
        }
        Err(_) => Line::NotText,
    }
}

/// What the terminal has shown of the agent's transcript, which it cannot take
/// back. Only complete lines are printed, so output never leaves the cursor in
/// the middle of a line someone may be typing on, and a line still being
/// written is shown once rather than again each time it grows.
#[derive(Default)]
struct ConsoleTranscript {
    shown: String,
}

impl ConsoleTranscript {
    fn is_empty(&self) -> bool {
        self.shown.is_empty()
    }

    /// What to print before a question: the line still being written too, which
    /// is usually what the question is about. If it does go on being written,
    /// it prints once more when it's complete.
    fn advance_to_question(&mut self, text: &str) -> String {
        if text.is_empty() || text.ends_with('\n') {
            return self.advance(text);
        }
        self.advance(&format!("{text}\n"))
    }

    /// What to print for the transcript now reading `text`. It usually only
    /// grew, but a step can settle after later text and the front drops once it
    /// is long. Steps recur, so a line diff may match a repeated line to any of
    /// its occurrences; sliding each change as far down as it goes makes what
    /// prints continue from what was shown, in order.
    fn advance(&mut self, text: &str) -> String {
        let complete = text.rfind('\n').map_or("", |end| &text[..=end]);
        // A line it has shown can go back to being held open; that's nothing new.
        if self.shown.starts_with(complete) {
            return String::new();
        }
        let delta = match complete.strip_prefix(self.shown.as_str()) {
            Some(grown) => grown.to_owned(),
            None => {
                let input = InternedInput::new(self.shown.as_str(), complete);
                let mut diff = Diff::compute(Algorithm::Myers, &input);
                diff.postprocess_no_heuristic(&input);
                diff.hunks()
                    .flat_map(|hunk| {
                        &input.after[hunk.after.start as usize..hunk.after.end as usize]
                    })
                    .map(|line| input.interner[*line])
                    .collect()
            }
        };
        self.shown.clear();
        self.shown.push_str(complete);
        delta
    }
}

/// A finished run's outcome. Runs in progress say nothing here: the transcript
/// already shows what they are doing.
fn console_run_outcome(run: &Run) -> Option<String> {
    let outcome = match run.state {
        State::Accepted | State::Running | State::Waiting => return None,
        State::Succeeded => "Finished",
        State::Failed => "Failed",
        State::Cancelled => "Stopped",
        State::Interrupted => "Interrupted, and it may have done some of its work",
    };
    let usage = &run.result.usage;
    Some(if usage.input_tokens + usage.output_tokens == 0 {
        outcome.to_owned()
    } else {
        format!(
            "{outcome} ({} input, {} output tokens)",
            usage.input_tokens, usage.output_tokens
        )
    })
}

/// Reads ask only for what changed, but a step that keeps running changes
/// nothing, and the console says so once it has taken a while. So while a run is
/// working, every eighth read (two seconds) asks for the transcript regardless.
fn console_read_cursor(generation: Option<u64>, working: bool, reads: u32) -> Option<u64> {
    generation.filter(|_| !working || !reads.is_multiple_of(8))
}

/// A request as someone answers it: what is being asked, then the exact IDs
/// `/answer` takes, which no other view of the console provides.
fn console_request(request: &cagents::chat::Request) -> String {
    use cagents::chat::Choice;
    use std::fmt::Write;
    let named = |id: &str, label: &str| {
        if label.is_empty() || label == id {
            id.to_owned()
        } else {
            format!("{id} ({label})")
        }
    };
    let choices = |choices: &[Choice]| {
        choices
            .iter()
            .map(|choice| {
                let name = named(&choice.id, &choice.label);
                if choice.description.is_empty() {
                    name
                } else {
                    format!("{name}: {}", choice.description)
                }
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    let mut text = format!("Input requested: {}\n", request.title);
    if !request.description.is_empty() {
        let _ = writeln!(text, "{}", request.description);
    }
    for field in &request.fields {
        let _ = write!(text, "Field {}", named(&field.id, &field.label));
        if !field.description.is_empty() && field.description != field.id {
            let _ = write!(text, ": {}", field.description);
        }
        if !field.choices.is_empty() {
            let _ = write!(text, "\nChoices: {}.", choices(&field.choices));
            if !field.choices_only {
                text.push_str(" Or an answer of your own.");
            }
        }
        if field.multiple {
            text.push_str("\nSeveral values allowed.");
        }
        if field.secret {
            text.push_str("\nThis is secret, and this console shows what you type.");
        } else if !field.initial.is_empty() {
            let _ = write!(text, "\nCurrently: {}.", field.initial);
        }
        text.push('\n');
    }
    let _ = writeln!(text, "Actions: {}", choices(&request.actions));
    let _ = write!(text, "Use /answer {} ACTION", request.id);
    // A note to the agent goes only with denying, so the example, which
    // answers with any action, leaves it out.
    let example = request
        .fields
        .iter()
        .filter(|field| field.id != cagents::chat::DENIAL_NOTE)
        .map(|field| serde_json::json!({"field": field.id, "values": ["VALUE"]}))
        .collect::<Vec<_>>();
    if !example.is_empty() {
        let _ = write!(text, " {}", serde_json::Value::Array(example));
    }
    super::printable_lines(&text)
}

/// Why the daemon refused what was typed, without the protocol's framing.
fn console_refusal(error: &ControlError) -> String {
    match error {
        ControlError::Remote { message, .. } => daemon_diagnostic(message).into_owned(),
        error => error.to_string(),
    }
}

fn console_input(line: &str) -> Result<ConsoleCommand, String> {
    use cagents::chat::Command;
    if line == "/interrupt" || line == "/interrupt --including-subagents" {
        return Ok(ConsoleCommand::Interrupt {
            including_subagents: line != "/interrupt",
        });
    }
    if let Some(answer) = line.strip_prefix("/answer ") {
        let mut words = answer.splitn(3, ' ');
        let request_id = words
            .next()
            .filter(|value| !value.is_empty())
            .ok_or("Missing request ID")?
            .into();
        let action = words
            .next()
            .filter(|value| !value.is_empty())
            .ok_or("Missing explicit action")?
            .into();
        let answers = match words.next() {
            Some(json) => {
                serde_json::from_str(json).map_err(|e| format!("Invalid answer fields: {e}"))?
            }
            None => Vec::new(),
        };
        return Ok(ConsoleCommand::Control(Command::Answer {
            request_id,
            action,
            answers,
        }));
    }
    if line.starts_with('/') {
        return Err("Commands: /interrupt [--including-subagents], /answer REQUEST ACTION [ANSWERS_JSON], /quit".into());
    }
    Ok(ConsoleCommand::Submit {
        prompt: line.into(),
        idempotency_key: uuid::Uuid::new_v4().to_string(),
    })
}
