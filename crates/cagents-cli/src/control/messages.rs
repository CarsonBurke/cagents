use super::*;
#[cfg(test)]
use cagents::agent_execution::mailbox::{Reach, Sent};
use cagents::agent_execution::{
    Authority, Operation, Reply,
    directory::WakeCost,
    mailbox::{
        Delivery, HELD_AT_LIMIT, Handed, Handoff, Inbox, MAX_MESSAGE_BYTES, Message, Outgoing,
        State, To, short,
    },
};
use cagents::control::grammar::messages::*;
use cagents::control::transcript_output::{
    Arrival, CHAT_REOPENED, MAY_HAVE_BEEN_SENT, arrival_phrase, receipt_recipient_label,
};
#[cfg(test)]
use cagents::control::transcript_output::{read_messages, read_sent_line};
use cagents::model::MessageId;
use cagents::terminal_ipc::named::{Recorded, SendAskingReply};

/// How often a waiting caller asks the daemon for a reply.
const REPLY_POLL: Duration = Duration::from_millis(500);
fn read(message: MessageArgs) -> Result<String, AppError> {
    agents::read_text(
        message.text,
        message.file,
        "message",
        "Give a message, --file FILE, or - to read standard input",
        MAX_MESSAGE_BYTES,
    )
}

/// Why a send failed. One whose answer was lost may have arrived, which the
/// caller must know before it sends the same thing again.
fn unsent(error: ControlError, answer_lost: bool) -> AppError {
    let why = error.told();
    let mut refusal = protocol_error(error);
    if answer_lost {
        refusal.message = perhaps_sent(&why);
    }
    refusal
}

fn perhaps_sent(why: &str) -> String {
    format!(
        "The background service didn't answer, so {MAY_HAVE_BEEN_SENT}. Check with its recipient before you send it again. ({why})"
    )
}

fn recipient(to: String) -> To {
    if to == "parent" {
        To::Parent
    } else {
        To::Session(to)
    }
}

/// The kind of the error `send` ends with where it left nothing, so that its
/// sender decides first whether waking the recipient is worth it.
pub(super) const ASKS_FIRST: &str = "asks_first";

pub(super) fn send(arguments: SendCommandArgs) -> Result<CommandOutput, AppError> {
    let mut client = Mailbox::connect()?;
    let outgoing = Outgoing {
        to: recipient(arguments.send.to),
        body: read(arguments.send.message)?,
        wait_ms: None,
    };
    let handed = if arguments.anyway {
        client.send(outgoing)?
    } else {
        client.send_asking(outgoing)?
    };
    Ok(CommandOutput {
        command: "send",
        human: delivery_lines(&handed),
        data: delivery_json(&handed),
    })
}

pub(super) fn ask(arguments: AskArgs) -> Result<CommandOutput, AppError> {
    let outgoing = Outgoing {
        to: recipient(arguments.send.to),
        body: read(arguments.send.message)?,
        wait_ms: None,
    };
    converse("ask", outgoing, arguments.timeout)
}

pub(super) fn reply(arguments: ReplyArgs) -> Result<CommandOutput, AppError> {
    let outgoing = Outgoing {
        to: To::Sender(arguments.id),
        body: read(arguments.message)?,
        wait_ms: None,
    };
    if arguments.wait {
        return converse("reply", outgoing, arguments.timeout);
    }
    let handed = Mailbox::connect()?.send(outgoing)?;
    Ok(CommandOutput {
        command: "reply",
        human: delivery_lines(&handed),
        data: delivery_json(&handed),
    })
}

pub(super) fn inbox(arguments: InboxArgs) -> Result<CommandOutput, AppError> {
    let mut client = Mailbox::connect()?;
    if arguments.all {
        let received = client.receive(Inbox {
            all: true,
            replies_to: None,
        })?;
        return Ok(recent_inbox(
            received,
            arguments.limit,
            arguments.full,
            &super::format::program(),
            super::budget::line_width(),
        ));
    }
    let query = Inbox {
        all: false,
        replies_to: None,
    };
    let messages = if arguments.wait {
        client.wait(query, arguments.timeout)?.unwrap_or_default()
    } else {
        client.read(query)?
    };
    Ok(new_messages(&messages, arguments.wait))
}

/// What `inbox` prints of the new `messages`. None after having `waited` is
/// a wait that ran out.
fn new_messages(messages: &[Message], waited: bool) -> CommandOutput {
    let mut data = json!({ "messages": messages });
    let human = if messages.is_empty() {
        if waited {
            data["outcome"] = json!("timed_out");
        }
        "No new messages".to_owned()
    } else {
        let mut lines: Vec<_> = messages.iter().map(message_lines).collect();
        lines.push(reply_hint(&super::format::program(), messages));
        lines.join("\n\n")
    };
    CommandOutput {
        command: "inbox",
        human,
        data,
    }
}

/// The lines of a received message's body `inbox --all` shows unless given
/// `--full`.
const RECEIVED_LINES: usize = 2;

/// What `inbox --all` prints of the recent messages it `received`, oldest
/// first as the daemon gives them. Those it newly received are shown whole,
/// since this read is how their recipient gets them; of those received
/// before, the newest `limit` are shown, each in its first lines unless
/// `full`, after a line counting the earlier ones. Scripts get every recent
/// message unless they ask for fewer.
fn recent_inbox(
    received: cagents::control::Received,
    limit: Option<usize>,
    full: bool,
    program: &str,
    width: usize,
) -> CommandOutput {
    let cagents::control::Received { messages, new } = received;
    let (fresh, earlier): (Vec<&Message>, Vec<&Message>) = messages
        .iter()
        .partition(|message| new.contains(&message.id));
    let shown = super::budget::rows(limit).min(earlier.len());
    let omitted = earlier.len() - shown;
    let earlier = &earlier[omitted..];
    let mut parts: Vec<String> = Vec::new();
    if omitted > 0 {
        parts.push(format!(
            "+{omitted} earlier message{}",
            if omitted == 1 { "" } else { "s" }
        ));
    }
    parts.extend(earlier.iter().map(|message| {
        if full {
            message_lines(message)
        } else {
            received_lines(message, width)
        }
    }));
    if !fresh.is_empty() && !earlier.is_empty() {
        parts.push("New:".to_owned());
    }
    parts.extend(fresh.iter().map(|message| message_lines(message)));
    let human = if parts.is_empty() {
        "No messages".to_owned()
    } else {
        let mut steps = Vec::new();
        if omitted > 0 {
            let full = if full { " --full" } else { "" };
            steps.push((
                format!("{program} inbox --all{full} --limit 0"),
                "lists them all",
            ));
        }
        if !full
            && earlier
                .iter()
                .any(|message| received_lines(message, width) != message_lines(message))
        {
            steps.push((
                format!("{program} inbox --all --full --limit {shown}"),
                "shows these whole",
            ));
        }
        let listed: Vec<Message> = earlier
            .iter()
            .chain(&fresh)
            .map(|message| (*message).clone())
            .collect();
        steps.push(reply_step(program, &listed));
        parts.push(super::format::hint(&steps));
        parts.join("\n\n")
    };
    let data = match limit {
        Some(_) => json!({
            "messages": messages
                .iter()
                .filter(|message| {
                    new.contains(&message.id) || earlier.iter().any(|shown| shown.id == message.id)
                })
                .collect::<Vec<_>>(),
            "omitted": omitted,
        }),
        None => json!({ "messages": messages }),
    };
    CommandOutput {
        command: "inbox",
        human,
        data,
    }
}

/// A message received before, as `inbox --all` shows it by default: its
/// heading and the first [`RECEIVED_LINES`] lines of its body, each cut to
/// `width` columns, how many lines it left out, and whether its receipt was
/// confirmed.
fn received_lines(message: &Message, width: usize) -> String {
    let whole = message_lines(&Message {
        state: State::Read,
        ..message.clone()
    });
    let mut lines = whole.lines();
    // A tab is as wide as the terminal makes it, so it is spaced out to be
    // measured.
    let mut shown: Vec<String> = lines
        .by_ref()
        .take(1 + RECEIVED_LINES)
        .map(|line| super::format::clip(&line.replace('\t', "    "), width))
        .collect();
    let rest = lines.count();
    if rest > 0 {
        shown.push(format!(
            "  … {rest} more line{}",
            if rest == 1 { "" } else { "s" }
        ));
    }
    if message.state == State::Pending {
        shown.push("Receipt not confirmed; this message may appear again.".to_owned());
    }
    shown.join("\n")
}

/// Sends a message the sender waits on, then waits for its reply.
fn converse(
    command: &'static str,
    mut outgoing: Outgoing,
    timeout: f64,
) -> Result<CommandOutput, AppError> {
    let mut client = Mailbox::connect()?;
    outgoing.wait_ms = Some((timeout * 1000.0).ceil() as u64);
    let handed = client.send(outgoing)?;
    let sent = &handed.delivery.sent;
    let mut data = delivery_json(&handed);
    // The daemon holds no reply for an asker no one can answer yet.
    if sent.message.wait_until_ms.is_none() {
        data["replies"] = json!([]);
        data["outcome"] = json!("pending");
        return Ok(CommandOutput {
            command,
            human: format!(
                "{}\nNot waiting, since no one can answer before then; a later reply arrives as a message.",
                delivery_lines(&handed)
            ),
            data,
        });
    }
    let query = Inbox {
        all: false,
        replies_to: Some(sent.message.id),
    };
    let replies = client.wait(query, timeout).map_err(|mut error| {
        // Asking again would send it twice.
        error.message = format!(
            "{}\nCould not wait for the reply, which arrives as a message: {}",
            delivery_lines(&handed),
            error.message
        );
        error.details = Some(json!({ "sent": data, "refusal": error.details }));
        error
    })?;
    match replies {
        Some(replies) => {
            data["replies"] = json!(replies);
            let replies = replies
                .iter()
                .map(message_lines)
                .collect::<Vec<_>>()
                .join("\n\n");
            Ok(CommandOutput {
                command,
                human: match cold_notice(&handed.delivery) {
                    Some(cold) => format!("{cold}\n\n{replies}"),
                    None => replies,
                },
                data,
            })
        }
        None => Err(AppError {
            kind: "timeout",
            message: format!(
                "{}\nNo reply within {timeout} s; a later reply arrives as a message.\n{}",
                delivery_lines(&handed),
                super::format::hint(&[
                    (format!("{} inbox", super::format::program()), "reads it",)
                ])
            ),
            details: Some(json!({ "sent": data })),
        }),
    }
}

/// A delivery as `--json` reports it: the message, how it reaches its
/// recipient, the recipient's session as `sessions --json` lists it, what
/// keeps the recipient from acting on it, in words, and how an agent
/// recipient takes it.
fn delivery_json(handed: &Handed) -> Value {
    let delivery = &handed.delivery;
    let recipient = delivery.recipient.as_ref().map(|member| {
        let mut recipient = super::sessions::session_json(member, delivery.sent.message.created_ms);
        // Reach and the listing are sampled separately. Record an exited
        // entry even if a session of the lineage is now live.
        if member.exited {
            recipient["exited"] = json!(true);
        }
        recipient
    });
    json!({
        "message": delivery.sent.message,
        "reach": delivery.sent.reach,
        "recipient": recipient,
        "notice": notice(handed),
        "agent": handed.agent,
        "taken": delivery.taken,
    })
}

/// The sent line; for an agent recipient, the run it took the message as;
/// then what keeps the recipient from acting on the message. The sent line
/// says a live conversation takes a message once idle; a limited one is idle
/// yet takes nothing, so the notice reads as a correction.
fn delivery_lines(handed: &Handed) -> String {
    let mut lines = vec![sent_line(&handed.delivery, handed.agent.as_ref())];
    if let Some(Handoff::Run { agent, run, start }) = &handed.agent {
        if matches!(
            start,
            cagents::agent_execution::Start::Sent { resumed: true }
        ) {
            lines.push(CHAT_REOPENED.into());
        }
        lines.push(format!(
            "It runs as run {} of agent {}.",
            short(*run),
            short(*agent)
        ));
    }
    if let Some(Handoff::Ended { agent, run, reason }) = &handed.agent {
        lines.push(format!(
            "It ran as run {} of agent {}, which ended without finishing: {}.",
            short(*run),
            short(*agent),
            reason.trim_end_matches('.')
        ));
    }
    if let Some(Handoff::Unknown { agent, run, reason }) = &handed.agent {
        let read =
            handed.delivery.sent.message.state == cagents::agent_execution::mailbox::State::Read;
        lines.push(if read {
            format!(
                "Run {} of agent {} ended without confirming it took it: {}. The agent read it with `cagents inbox` meanwhile, so there is no need to send it again.",
                short(*run),
                short(*agent),
                reason.trim_end_matches('.')
            )
        } else {
            format!(
                "It went to agent {} as run {}, which ended without proof of whether the agent received it: {}. Inspect that chat before sending it again.",
                short(*agent),
                short(*run),
                reason.trim_end_matches('.')
            )
        });
    }
    if let Some(notice) = notice(handed) {
        lines.push(format!("But {notice}"));
    }
    lines.extend(cold_notice(&handed.delivery));
    lines.join("\n")
}

/// Why the recipient cannot act on a message now, when it cannot: its usage
/// limit; or why the agent cagents hosts for it did not take it as a run, so
/// it arrives as the sent line says a message to any session does.
fn notice(handed: &Handed) -> Option<String> {
    let held = match &handed.agent {
        Some(Handoff::Held { reason, .. }) => Some(reason.as_str()),
        _ => None,
    };
    let not_started = || {
        held.map(|reason| {
            format!(
                "cagents did not start a run of that agent with it: {}.",
                reason.trim_end_matches('.')
            )
        })
    };
    if held.is_some_and(|reason| reason != HELD_AT_LIMIT) {
        return not_started();
    }
    // An agent takes one past its limit only to go on under another account.
    let at_limit = handed.agent.is_none() || held.is_some();
    recipient_notice(&handed.delivery, at_limit).or_else(not_started)
}

/// Why the recipient cannot act on a message now, when it cannot: its usage
/// limit holds the message, where it is `at_limit`. An account the latest reading
/// shows out of allowance is a warning, since that reading can be out of date.
fn recipient_notice(delivery: &Delivery, at_limit: bool) -> Option<String> {
    let member = delivery.recipient.as_ref()?;
    let now = super::sessions::now_ms();
    // As the sent line names it, so the two lines read as one.
    let id = format!("session {}", short(member.session.id));
    if let Some(limit) = &member.limit {
        if !at_limit {
            return None;
        }
        let until = if limit.resets_at.is_some() {
            "so it holds the message until then"
        } else {
            "so it holds the message until the limit resets or that chat continues"
        };
        return Some(format!(
            "{id} is stopped by a usage limit ({}), {until}; no reply can come before.",
            super::sessions::limit_phrase(limit, now)
        ));
    }
    let account = member.account.as_ref()?;
    (account.standing() == Some(cagents::account::UsageStatus::Limited)).then(|| {
        format!(
            "{id}'s account is at its usage limit as last read ({}); it may not be able to act on the message until it resets.",
            super::sessions::account_phrase(account, now)
        )
    })
}

/// Why `send` left nothing for `session`, and what reads it without waking it.
fn asks_first(session: TerminalId, cost: WakeCost) -> AppError {
    let transcript = format!("{} transcript {}", format::program(), short(session));
    AppError {
        kind: ASKS_FIRST,
        message: format!(
            "{}\n{}",
            super::sessions::asks_first(cost),
            format::hint(&[(transcript, "reads what it knows without waking it")])
        ),
        details: Some(json!({
            "sent": false,
            "session": session,
            "inactive_seconds": cost.inactive_ms / 1000,
            "context_tokens": cost.context_tokens,
        })),
    }
}

/// That the message woke a recipient whose prompt cache had likely expired,
/// so its provider reads the conversation's whole context again. It is
/// judged as the daemon listed the recipient when it took the message, not
/// when the sender reads this, which may be after waiting for a reply. A
/// recipient a usage limit stops reads nothing until the limit lifts.
fn cold_notice(delivery: &Delivery) -> Option<String> {
    let recipient = delivery.recipient.as_ref()?;
    let cost = recipient.wake_cost(delivery.sent.message.created_ms)?;
    let who = format!("Session {}", short(recipient.session.id));
    Some(super::sessions::cold_wake(&who, cost))
}

fn sent_line(delivery: &Delivery, agent: Option<&Handoff>) -> String {
    let sent = &delivery.sent;
    let message = &sent.message;
    let live = delivery
        .recipient
        .as_ref()
        .filter(|member| !member.exited)
        .map(|member| (member.session.id, member.session.title.as_deref()));
    let recipient = receipt_recipient_label(sent, live);
    let what = if message.reply_to.is_some() {
        "Replied"
    } else {
        "Sent"
    };
    format!(
        "{what} {} to {recipient}; {}",
        short(message.id),
        arrival_phrase(Arrival::of(
            sent,
            agent,
            delivery
                .recipient
                .as_ref()
                .map(|member| member.session.state),
            delivery.taken,
        ))
    )
}

/// How to answer `messages`: the one by its ID, or any of several.
pub(super) fn reply_step(program: &str, messages: &[Message]) -> (String, &'static str) {
    match messages {
        [message] => (
            format!("{program} reply {} MESSAGE", short(message.id)),
            "answers it",
        ),
        _ => (format!("{program} reply ID MESSAGE"), "answers one"),
    }
}

fn reply_hint(program: &str, messages: &[Message]) -> String {
    super::format::hint(&[reply_step(program, messages)])
}

/// A message as `inbox`, `ask` and `agent wait` print it.
pub(super) fn message_lines(message: &Message) -> String {
    let mut heading = format!("{}  from {}", short(message.id), message.from.label());
    if let Some(original) = message.reply_to {
        heading.push_str(&format!(", replying to {}", short(original)));
    }
    if message
        .wait_until_ms
        .is_some_and(|until| until > cagents::chat::now_ms().unwrap_or(0))
    {
        heading.push_str(" (waiting for your reply)");
    }
    let body: Vec<_> = message
        .body
        .trim_end()
        .lines()
        .map(|line| format!("  {}", printable(line)))
        .collect();
    let mut rendered = format!("{heading}\n{}", body.join("\n"));
    if message.state == State::Pending {
        rendered.push_str("\nReceipt not confirmed; this message may appear again.");
    }
    rendered
}

/// A line as a terminal may print it: control characters, which could
/// retitle or reprogram the terminal, are shown escaped.
pub(super) fn printable(line: &str) -> String {
    let mut printed = String::with_capacity(line.len());
    for c in line.chars() {
        if c.is_control() && c != '\t' {
            printed.extend(c.escape_default());
        } else {
            printed.push(c);
        }
    }
    printed
}

/// Leaves a message once under the ID it is given.
type SendsOnce = fn(
    &mut ControlClient,
    Authority,
    MessageId,
    Outgoing,
) -> Result<Option<SendAskingReply>, ControlError>;

/// One connection's worth of mailbox calls under the caller's authority.
struct Mailbox {
    authority: Authority,
    client: ControlClient,
}

impl Mailbox {
    fn connect() -> Result<Self, AppError> {
        let client = control_daemon_client()?;
        Ok(Self {
            authority: Authority::from_environment(),
            client,
        })
    }

    fn send(&mut self, outgoing: Outgoing) -> Result<Handed, AppError> {
        self.send_as(outgoing, |client, authority, id, outgoing| {
            let handed = client.send_once(authority, id, outgoing)?;
            Ok(handed.map(|handed| SendAskingReply::Handed(Box::new(Recorded(handed)))))
        })
    }

    /// [`Self::send`], but for a message that would wake its recipient at a
    /// cost worth asking about, which is an error and leaves nothing. A
    /// daemon that predates asking sends it.
    fn send_asking(&mut self, outgoing: Outgoing) -> Result<Handed, AppError> {
        self.send_as(outgoing, ControlClient::send_asking)
    }

    fn send_as(&mut self, outgoing: Outgoing, once: SendsOnce) -> Result<Handed, AppError> {
        outgoing
            .validate()
            .map_err(|e| AppError::new("message", e))?;
        let mut handed = match self.send_once(&outgoing, once)? {
            Some(SendAskingReply::Handed(handed)) => handed.0,
            Some(SendAskingReply::Asks { session, cost }) => return Err(asks_first(session, cost)),
            None => self.send_to_older(outgoing)?,
        };
        if let Some(
            Handoff::Held { reason, .. }
            | Handoff::Ended { reason, .. }
            | Handoff::Unknown { reason, .. },
        ) = &mut handed.agent
        {
            format::qualify_diagnostic(reason);
        }
        Ok(handed)
    }

    /// Sends under an ID of its own, so that when the daemon goes away before
    /// it answers, the one that takes over can be asked again and leaves
    /// nothing twice. `None` where the daemon predates such sends and was
    /// asked nothing.
    fn send_once(
        &mut self,
        outgoing: &Outgoing,
        once: SendsOnce,
    ) -> Result<Option<SendAskingReply>, AppError> {
        let id = MessageId::new();
        let authority = &self.authority;
        // Whether a daemon was asked and may have left the message unheard.
        let mut lost = false;
        let sent = super::patience::repeating(&mut self.client, |client| {
            let sent = once(client, authority.clone(), id, outgoing.clone());
            lost |= sent
                .as_ref()
                .is_err_and(ControlError::may_have_been_carried_out);
            sent
        });
        match sent {
            // An older daemon took over: it can't tell whether the message is
            // there, and would leave a second one.
            Ok(None) if lost => Err(AppError::new(
                "message",
                perhaps_sent("an older background service took over"),
            )),
            Ok(sent) => Ok(sent),
            Err(error) => Err(unsent(error, lost)),
        }
    }

    fn send_to_older(&mut self, outgoing: Outgoing) -> Result<Handed, AppError> {
        match self
            .client
            .agent(self.authority.clone(), Operation::Deliver(outgoing))
        {
            Ok(Reply::Handed(handed)) => Ok(handed),
            Ok(_) => Err(AppError::new("message", "Unexpected send response")),
            Err(error) => {
                let lost = error.may_have_been_carried_out();
                Err(unsent(error, lost))
            }
        }
    }

    /// Reads as [`Self::read`] does, and says which messages the read newly
    /// received.
    fn receive(&mut self, query: Inbox) -> Result<cagents::control::Received, AppError> {
        match self
            .client
            .receive_before(self.authority.clone(), query, None)
            .map_err(protocol_error)?
        {
            Ok(received) => Ok(received),
            Err(_) => Err(AppError::new("inbox", "Unexpected inbox response")),
        }
    }

    fn read(&mut self, query: Inbox) -> Result<Vec<Message>, AppError> {
        let reply = self
            .client
            .agent(self.authority.clone(), Operation::Inbox(query))
            .map_err(protocol_error)?;
        inbox_messages(reply)
    }

    /// Reads until something matches `query`, or returns `None` once
    /// `timeout` seconds pass first. Every poll shares the wait's deadline,
    /// including time spent waiting for the daemon to answer, or for the next
    /// one to take over.
    fn wait(&mut self, query: Inbox, timeout: f64) -> Result<Option<Vec<Message>>, AppError> {
        let deadline = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < deadline {
            let asked = super::patience::patiently(&mut self.client, Some(deadline), |client| {
                client.agent_before(
                    self.authority.clone(),
                    Operation::Inbox(query.clone()),
                    Some(super::patience::poll_deadline(deadline)),
                )
            });
            let reply = match asked {
                Ok(reply) => reply,
                Err(error) if is_timeout_error(&error) => return Ok(None),
                Err(error) => return Err(protocol_error(error)),
            };
            let messages = inbox_messages(reply)?;
            if !messages.is_empty() {
                return Ok(Some(messages));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(REPLY_POLL.min(remaining));
        }
        Ok(None)
    }
}

fn inbox_messages(reply: Reply) -> Result<Vec<Message>, AppError> {
    match reply {
        Reply::Inbox(messages) => Ok(messages),
        _ => Err(AppError::new("inbox", "Unexpected inbox response")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(arguments: &[&str]) -> Result<TopCommand, clap::Error> {
        Cli::try_parse_from(std::iter::once("cagents").chain(arguments.iter().copied()))
            .map(|cli| cli.command)
    }

    #[test]
    fn only_a_wait_that_ran_out_is_no_success() {
        assert_eq!(new_messages(&[], true).data["outcome"], "timed_out");
        assert!(new_messages(&[], false).data.get("outcome").is_none());
    }

    /// A message that was not sent says what it would cost and what sends it,
    /// and scripts tell it from a failure.
    #[test]
    fn a_message_not_sent_says_what_waking_its_recipient_costs() {
        let session: TerminalId = "d7f07b0d-0000-4000-8000-000000000000".parse().unwrap();
        let error = asks_first(
            session,
            WakeCost {
                inactive_ms: 14 * 3600 * 1000 + 59 * 60 * 1000,
                context_tokens: 160_000,
            },
        );
        assert_eq!(
            error.message.lines().next(),
            Some(
                "Not sent: the chat has been inactive for 14 hours, so waking it rereads 160k tokens. Send with --anyway if it's worth it."
            )
        );
        assert!(
            error
                .message
                .contains("transcript d7f07b0d` reads what it knows without waking it"),
            "{}",
            error.message
        );
        assert_eq!(error.kind, ASKS_FIRST);
        assert_eq!(
            error.details,
            Some(json!({
                "sent": false,
                "session": session,
                "inactive_seconds": 53_940,
                "context_tokens": 160_000,
            }))
        );
        let after = |inactive_ms| {
            super::super::sessions::cold_wake(
                "It",
                WakeCost {
                    inactive_ms,
                    context_tokens: 200_000,
                },
            )
        };
        for (inactive_ms, said) in [
            (61 * 60 * 1000, "1 hour"),
            (5 * 60 * 1000, "5 minutes"),
            (26 * 3600 * 1000, "1 day"),
            (72 * 3600 * 1000, "3 days"),
        ] {
            assert_eq!(
                after(inactive_ms),
                format!("It had been inactive for {said}, so waking it rereads 200k tokens.")
            );
        }
    }

    #[test]
    fn messages_name_their_recipient_and_wait_within_bounds() {
        assert!(parse(&["send", "parent", "-q is not a flag"]).is_err());
        assert!(parse(&["send", "parent", "--wait"]).is_err());
        assert!(parse(&["ask", "1a2b", "--timeout", "1", "--bogus-flag"]).is_err());
        assert!(parse(&["reply", "7f3e", "--bogus-flag"]).is_err());
        let TopCommand::Send(send) = parse(&["send", "parent", "--", "-q is not a flag"]).unwrap()
        else {
            panic!("send")
        };
        assert_eq!(recipient(send.send.to), To::Parent);
        assert_eq!(send.send.message.text.as_deref(), Some("-q is not a flag"));
        assert!(!send.anyway);
        let TopCommand::Send(send) = parse(&["send", "reviewer", "Check the result"]).unwrap()
        else {
            panic!("send by name")
        };
        assert_eq!(recipient(send.send.to), To::Session("reviewer".into()));
        let TopCommand::Send(send) = parse(&["send", "reviewer", "Hi", "--anyway"]).unwrap() else {
            panic!("send anyway")
        };
        assert!(send.anyway);
        for command in ["ask", "reply"] {
            assert!(parse(&[command, "reviewer", "Hi", "--anyway"]).is_err());
        }
        let TopCommand::Ask(ask) = parse(&["ask", "1a2b", "Which branch?"]).unwrap() else {
            panic!("ask")
        };
        assert_eq!(recipient(ask.send.to), To::Session("1a2b".into()));
        assert_eq!(ask.timeout, 90.0);
        assert!(parse(&["ask", "1a2b", "hi", "--timeout", "3601"]).is_err());
        assert!(parse(&["reply", "7f3e", "hi", "--timeout", "5"]).is_err());
        let TopCommand::Reply(reply) =
            parse(&["reply", "7f3e", "--file", "/dev/null", "--wait"]).unwrap()
        else {
            panic!("reply")
        };
        assert!(reply.wait && reply.message.file.is_some());
        assert!(parse(&["inbox", "--all", "--wait"]).is_err());
        assert!(matches!(parse(&["inbox"]).unwrap(), TopCommand::Inbox(_)));
    }

    #[test]
    fn waiting_mailbox_bounds_stalled_poll_io_and_restores_socket_timeout() {
        let (client_stream, mut server_stream) = UnixStream::pair().unwrap();
        let (release, released) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(request.request, ClientRequest::Connect { .. }));
            let proof = HostSessionProof {
                host_session_id: cagents::model::HostSessionId::new("mailbox-deadline"),
                boot_id: cagents::model::BootId::new("boot"),
                host_incarnation: cagents::model::HostIncarnation::new("incarnation"),
            };
            write_frame(
                &mut server_stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof,
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();
            let request: ClientEnvelope = read_frame(&mut server_stream).unwrap().unwrap();
            assert!(matches!(
                request.request,
                ClientRequest::Agent {
                    operation: Operation::PeekInbox(_),
                    ..
                }
            ));
            // Hold the response until the caller returns; no timing-sensitive
            // sleep or late reply can make the deadline assertion pass.
            released.recv().unwrap();
        });
        let client = ControlClient::from_stream(client_stream).unwrap();
        client
            .test_stream()
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let mut mailbox = Mailbox {
            authority: Authority::default(),
            client,
        };
        let result = mailbox.wait(
            Inbox {
                all: false,
                replies_to: None,
            },
            0.02,
        );
        release.send(()).unwrap();
        server.join().unwrap();
        assert!(
            matches!(result, Ok(None)),
            "a stalled poll must end as the requested wait timeout: {result:?}"
        );
        assert_eq!(
            mailbox.client.test_stream().read_timeout().unwrap(),
            Some(IO_TIMEOUT)
        );
    }

    #[test]
    fn a_printed_message_cannot_reprogram_the_terminal() {
        assert_eq!(
            printable("\u{1b}]52;c;aGk=\u{7}tab\there"),
            "\\u{1b}]52;c;aGk=\\u{7}tab\there"
        );
    }

    /// #7377: `inbox --all` shows the newest page of messages received
    /// before, each in its first lines, after a line counting the earlier
    /// ones, then those it newly received whole, and says how to see the
    /// rest; scripts still get every recent message unless they ask for
    /// fewer.
    #[test]
    fn a_full_inbox_shows_new_messages_whole_and_a_page_of_the_rest_in_brief() {
        let message = |index: usize| Message {
            id: cagents::model::MessageId::new(),
            from: cagents::agent_execution::mailbox::Party::user(),
            to: cagents::agent_execution::mailbox::Party::user(),
            reply_to: None,
            body: (0..40)
                .map(|line| format!("message {index}, line {line}: {}", "word ".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n"),
            wait_until_ms: None,
            state: State::Read,
            created_ms: 1_000 + index as u64,
        };
        // Oldest first, as the daemon gives them; the newest is new.
        let messages: Vec<Message> = (0..50).map(message).collect();
        let received = || cagents::control::Received {
            messages: messages.clone(),
            new: vec![messages[49].id],
        };
        let before: usize = messages.iter().map(|m| message_lines(m).len()).sum();
        let output = recent_inbox(received(), None, false, "cagents", 120);
        let human = &output.human;
        assert!(human.starts_with("+29 earlier messages\n\n"), "{human}");
        assert!(!human.contains("message 28,"), "{human}");
        assert!(human.contains("message 29, line 1: "), "{human}");
        assert!(!human.contains("message 29, line 2: "), "{human}");
        assert!(human.contains("\n  … 38 more lines\n"), "{human}");
        let (received_before, fresh) = human.split_once("\n\nNew:\n\n").unwrap();
        assert!(received_before.contains("message 48, line 1: "), "{human}");
        // The new message is whole.
        assert!(fresh.contains("message 49, line 39: "), "{human}");
        assert!(
            human.ends_with(
                "hint: `cagents inbox --all --limit 0` lists them all; \
                 `cagents inbox --all --full --limit 20` shows these whole; \
                 `cagents reply ID MESSAGE` answers one"
            ),
            "{human}"
        );
        assert!(
            received_before
                .lines()
                .all(|line| unicode_width::UnicodeWidthStr::width(line) <= 120),
            "{human}"
        );
        assert!(
            human.len() < before / 10,
            "{} of {before} bytes",
            human.len()
        );
        assert_eq!(output.data["messages"].as_array().unwrap().len(), 50);
        assert!(output.data.get("omitted").is_none());

        let limited = recent_inbox(received(), Some(3), true, "cagents", 120);
        assert_eq!(limited.data["messages"].as_array().unwrap().len(), 4);
        assert_eq!(limited.data["omitted"], 46);
        assert!(limited.human.contains("message 46, line 39: "));
        assert!(!limited.human.contains("message 45,"));
        assert!(!limited.human.contains("shows these whole"));
        assert!(
            limited
                .human
                .contains("`cagents inbox --all --full --limit 0` lists them all")
        );

        // A receipt not confirmed is said even in brief.
        let mut unconfirmed = message(0);
        unconfirmed.state = State::Pending;
        assert!(received_lines(&unconfirmed, 120).ends_with("this message may appear again."));
        assert_eq!(
            recent_inbox(
                cagents::control::Received {
                    messages: Vec::new(),
                    new: Vec::new(),
                },
                None,
                false,
                "cagents",
                120
            )
            .human,
            "No messages"
        );
    }

    #[test]
    fn a_sent_line_says_how_the_message_arrives() {
        let message = Message {
            id: cagents::model::MessageId::new(),
            from: cagents::agent_execution::mailbox::Party::user(),
            to: cagents::agent_execution::mailbox::Party {
                lineage: Some(cagents::agent_execution::Lineage(TerminalId::new())),
                session: None,
                title: Some("Fix login".into()),
                device: None,
            },
            reply_to: None,
            body: "hi".into(),
            wait_until_ms: None,
            state: cagents::agent_execution::mailbox::State::Pending,
            created_ms: 0,
        };
        let line = sent_line(
            &Delivery {
                sent: Sent {
                    message: message.clone(),
                    reach: Reach::Conversation,
                },
                recipient: None,
                taken: None,
            },
            None,
        );
        assert!(line.starts_with(&format!("Sent {} to session ", short(message.id))));
        assert!(
            line.contains("\"Fix login\"; it arrives as soon as"),
            "{line}"
        );
        let mut to_user = message;
        to_user.to = cagents::agent_execution::mailbox::Party::user();
        assert!(
            sent_line(
                &Delivery {
                    sent: Sent {
                        message: to_user,
                        reach: Reach::Inbox,
                    },
                    recipient: None,
                    taken: None,
                },
                None,
            )
            .ends_with("to the user; the user reads it with `cagents inbox`")
        );
    }

    #[test]
    fn a_live_successor_is_named_in_the_sent_line_and_the_limit_notice() {
        use cagents::agent_execution::directory::{
            Entry, Member, Relation, SessionAccount, Surface, UsageLimit,
        };
        let first_session: TerminalId = "7ced022f-0000-4000-8000-000000000000".parse().unwrap();
        let id: TerminalId = "d7f07b0d-0000-4000-8000-000000000000".parse().unwrap();
        let lineage = cagents::agent_execution::Lineage(first_session);
        let message = Message {
            id: cagents::model::MessageId::new(),
            from: cagents::agent_execution::mailbox::Party::user(),
            to: cagents::agent_execution::mailbox::Party {
                lineage: Some(lineage),
                session: None,
                title: Some("Previous title".into()),
                device: None,
            },
            reply_to: None,
            body: "hi".into(),
            wait_until_ms: None,
            state: cagents::agent_execution::mailbox::State::Pending,
            created_ms: 0,
        };
        let session = Entry {
            id,
            surface: Surface::Chat,
            provider: Some(cagents::agent::Provider::Claude),
            title: Some("Fix login".into()),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state: cagents::agent::ActivityState::Idle,
            directory: None,
            worktree: None,
            project: None,
            project_name: None,
            delegation: None,
            relation: Relation::Peer,
            lineage,
        };
        let mut handed = Handed {
            delivery: Delivery {
                sent: Sent {
                    message,
                    reach: Reach::Conversation,
                },
                recipient: Some(Member {
                    session,
                    exited: false,
                    failure: Some("Claude weekly limit reached · resets 3pm".into()),
                    active_at: None,
                    limit: Some(UsageLimit {
                        summary: "Claude weekly limit reached".into(),
                        reset: Some("3pm".into()),
                        resets_at: None,
                    }),
                    account: None,
                    cache: None,
                    context: None,
                    request: None,
                    background: None,
                    standing: None,
                }),
                taken: None,
            },
            agent: None,
        };
        let lines = delivery_lines(&handed);
        let (first, notice) = lines.split_once('\n').unwrap();
        assert_eq!(
            first,
            format!(
                "Sent {} to session d7f07b0d \"Fix login\"; it arrives as soon as that conversation is idle",
                short(handed.delivery.sent.message.id)
            )
        );
        assert_eq!(
            notice,
            format!(
                "But session {} is stopped by a usage limit (Claude weekly limit reached, resets 3pm), so it holds the message until the limit resets or that chat continues; no reply can come before.",
                short(id)
            )
        );
        handed.agent = Some(Handoff::Run {
            agent: cagents::model::AgentId::new(),
            run: cagents::model::RunId::new(),
            start: cagents::agent_execution::Start::Sent { resumed: false },
        });
        assert_eq!(
            super::notice(&handed),
            None,
            "it goes on under another account"
        );
        let mut held = |reason: &str| {
            handed.agent = Some(Handoff::Held {
                agent: cagents::model::AgentId::new(),
                reason: reason.into(),
            });
            super::notice(&handed)
        };
        assert_eq!(held(HELD_AT_LIMIT).as_deref(), notice.strip_prefix("But "));
        assert_eq!(
            held("The person closed its conversation").as_deref(),
            Some(
                "cagents did not start a run of that agent with it: The person closed its conversation."
            )
        );
        // With no limit of its own, its account can still read as used up.
        let mut unlimited = handed.clone();
        let recipient = unlimited.delivery.recipient.as_mut().unwrap();
        recipient.limit = None;
        recipient.account = Some(SessionAccount {
            id: cagents::account::Account::system(cagents::agent::Provider::Claude).id(),
            label: None,
            status: Some(cagents::account::UsageStatus::Limited),
            remaining: Vec::new(),
            stale: false,
            observed_at: None,
            ordinary_usage_allowed: None,
        });
        assert_eq!(
            super::notice(&unlimited).as_deref(),
            Some(
                "cagents did not start a run of that agent with it: The person closed its conversation."
            )
        );
        for agent in [
            None,
            Some(Handoff::Held {
                agent: cagents::model::AgentId::new(),
                reason: HELD_AT_LIMIT.into(),
            }),
        ] {
            unlimited.agent = agent;
            let said = super::notice(&unlimited).unwrap();
            assert!(said.contains("account is at its usage limit"), "{said}");
        }
        handed.agent = None;
        let value = delivery_json(&handed);
        assert_eq!(value["recipient"]["id"], json!(id));
        assert_eq!(value["message"]["to"]["lineage"], json!(lineage));
        assert_eq!(value["message"]["to"]["session"], Value::Null);
        assert_eq!(value["recipient"]["state"], "Limited");
        let cache = cagents::agent_execution::directory::PromptCache {
            requested_at: 0,
            ttl_ms: 60_000,
            basis: cagents::agent_execution::directory::TtlBasis::Observed,
            context_tokens: 1_250_000,
        };
        // Judged when the daemon took the message, however long the sender
        // then waited.
        let mut delivery = handed.delivery.clone();
        delivery.recipient.as_mut().unwrap().cache = Some(cache);
        delivery.sent.message.created_ms = 60_000;
        assert_eq!(
            cold_notice(&delivery),
            None,
            "limited, so nothing reads it yet"
        );
        delivery.recipient.as_mut().unwrap().limit = None;
        delivery.sent.message.created_ms = 30_000;
        assert_eq!(cold_notice(&delivery), None, "still warm");
        delivery.sent.message.created_ms = 60_000;
        assert_eq!(
            cold_notice(&delivery),
            Some(format!(
                "Session {} had been inactive for 1 minute, so waking it rereads 1.2M tokens.",
                short(id)
            ))
        );
        assert_eq!(
            delivery_json(&Handed {
                delivery: delivery.clone(),
                agent: None,
            })["recipient"]["cache"]["cold"],
            true,
            "judged when the daemon took the message"
        );
        assert_eq!(value["notice"], notice.strip_prefix("But ").unwrap());
        assert_eq!(
            value["message"]["id"],
            json!(handed.delivery.sent.message.id)
        );

        // A reading that shows the account spent only warns, since it can be
        // out of date.
        let recipient = handed.delivery.recipient.as_mut().unwrap();
        recipient.limit = None;
        recipient.account = Some(SessionAccount {
            id: "claude/system".parse().unwrap(),
            label: None,
            status: Some(cagents::account::UsageStatus::Limited),
            remaining: Vec::new(),
            stale: true,
            observed_at: None,
            ordinary_usage_allowed: None,
        });
        let notice = recipient_notice(&handed.delivery, true).unwrap();
        assert!(
            notice.starts_with(&format!(
                "session {}'s account is at its usage limit as last read",
                short(id)
            )),
            "{notice}"
        );
        handed.delivery.recipient.as_mut().unwrap().account = None;
        assert_eq!(delivery_lines(&handed), sent_line(&handed.delivery, None));
        assert!(delivery_json(&handed)["notice"].is_null());

        // A CLI from before protocol 261 tells how the conversation took the
        // message by the message's state and the recipient's, which the
        // daemon sends it so, whatever the listing said.
        {
            use cagents::agent::ActivityState;
            use cagents::agent_execution::mailbox::{State, Taken};
            use cagents::terminal_ipc::{CONVERSATION_TAKING, decoding_from, encoding_for};
            for (taken, arrival) in [
                (Taken::Steered, Arrival::Steered),
                (Taken::NextStep, Arrival::Steered),
                (Taken::Prompted, Arrival::Prompted),
                (Taken::Unconfirmed, Arrival::WhenIdle),
            ] {
                let mut delivery = handed.delivery.clone();
                delivery.sent.message.state = State::Delivered;
                delivery.recipient.as_mut().unwrap().session.state = match taken {
                    Taken::Prompted => ActivityState::Working,
                    _ => ActivityState::Idle,
                };
                delivery.taken = Some(taken);
                let older = CONVERSATION_TAKING - 1;
                let sent = encoding_for(older, || postcard::to_stdvec(&delivery)).unwrap();
                let read: Delivery = decoding_from(older, || postcard::from_bytes(&sent)).unwrap();
                assert_eq!(read.taken, None);
                let state = read.recipient.as_ref().map(|member| member.session.state);
                assert_eq!(
                    Arrival::of(&read.sent, None, state, read.taken),
                    arrival,
                    "{taken:?}"
                );
                // A current CLI reads it as it is.
                let sent =
                    encoding_for(CONVERSATION_TAKING, || postcard::to_stdvec(&delivery)).unwrap();
                let read: Delivery =
                    decoding_from(CONVERSATION_TAKING, || postcard::from_bytes(&sent)).unwrap();
                assert_eq!(read, delivery);
            }
        }

        handed.delivery.sent.reach = Reach::Offline;
        handed.delivery.sent.message.to.title = None;
        handed.delivery.recipient.as_mut().unwrap().exited = true;
        let line = delivery_lines(&handed);
        assert!(line.contains("to session 7ced022f;"), "{line}");
        assert_eq!(delivery_json(&handed)["recipient"]["exited"], json!(true));
    }

    #[test]
    fn a_message_an_agent_takes_as_a_run_says_how_it_started() {
        use cagents::agent_execution::Start;
        let agent = cagents::model::AgentId::new();
        let run = cagents::model::RunId::new();
        let lineage = cagents::agent_execution::Lineage(TerminalId::new());
        let handed = |handoff: Option<Handoff>| Handed {
            delivery: Delivery {
                sent: Sent {
                    message: Message {
                        id: cagents::model::MessageId::new(),
                        from: cagents::agent_execution::mailbox::Party::user(),
                        to: cagents::agent_execution::mailbox::Party {
                            lineage: Some(lineage),
                            session: None,
                            title: Some("Fix login".into()),
                            device: None,
                        },
                        reply_to: None,
                        body: "hi".into(),
                        wait_until_ms: None,
                        state: cagents::agent_execution::mailbox::State::Pending,
                        created_ms: 0,
                    },
                    reach: Reach::Conversation,
                },
                recipient: None,
                taken: None,
            },
            agent: handoff,
        };

        let started = delivery_lines(&handed(Some(Handoff::Run {
            agent,
            run,
            start: Start::Sent { resumed: false },
        })));
        let lines: Vec<_> = started.lines().collect();
        assert!(
            lines[0].ends_with("\"Fix login\"; that agent started a run with it now"),
            "{started}"
        );
        assert_eq!(
            lines[1],
            format!("It runs as run {} of agent {}.", short(run), short(agent))
        );
        assert_eq!(lines.len(), 2);

        let reopened = delivery_lines(&handed(Some(Handoff::Run {
            agent,
            run,
            start: Start::Sent { resumed: true },
        })));
        assert_eq!(
            reopened.lines().nth(1),
            Some("Its chat had stopped, so cagents reopened it to take the message.")
        );

        for queued in [
            Handoff::Run {
                agent,
                run,
                start: Start::Queued { behind: None },
            },
            Handoff::Waiting {
                agent,
                behind: Some(cagents::model::RunId::new()),
            },
        ] {
            let lines = delivery_lines(&handed(Some(queued)));
            assert!(
                lines
                    .lines()
                    .next()
                    .unwrap()
                    .ends_with("that agent takes it as its next run once its current work ends"),
                "{lines}"
            );
        }

        // An agent that cannot take the message now says why, and the
        // message waits where the session-level line says it does.
        let held = handed(Some(Handoff::Held {
            agent,
            reason: "This agent's provider stopped. Resume it from its pane.".into(),
        }));
        let lines = delivery_lines(&held);
        let (first, notice) = lines.split_once('\n').unwrap();
        assert!(
            first.ends_with("it arrives as soon as that conversation is idle"),
            "{first}"
        );
        assert_eq!(
            notice,
            "But cagents did not start a run of that agent with it: This agent's provider stopped. Resume it from its pane."
        );
        let value = delivery_json(&held);
        assert_eq!(value["notice"], notice.strip_prefix("But ").unwrap());
        assert!(value["agent"]["Held"]["reason"].is_string(), "{value}");

        // A run interrupted with no proof of whether the agent received the
        // message neither claims it arrives nor that nothing was sent.
        let lines = delivery_lines(&handed(Some(Handoff::Unknown {
            agent,
            run,
            reason: "The provider restarted during the turn.".into(),
        })));
        let lines: Vec<_> = lines.lines().collect();
        assert!(
            lines[0].ends_with("\"Fix login\"; whether that agent received it is unknown"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "It went to agent {} as run {}, which ended without proof of whether the agent received it: The provider restarted during the turn. Inspect that chat before sending it again.",
                short(agent),
                short(run)
            )
        );
        assert_eq!(lines.len(), 2);

        // One whose run ended unconfirmed, but which the agent read meanwhile,
        // says it arrived.
        let mut read = handed(Some(Handoff::Unknown {
            agent,
            run,
            reason: "The provider restarted during the turn.".into(),
        }));
        read.delivery.sent.message.state = cagents::agent_execution::mailbox::State::Read;
        let lines = delivery_lines(&read);
        let lines: Vec<_> = lines.lines().collect();
        assert!(
            lines[0].ends_with("\"Fix login\"; that agent read it with `cagents inbox`"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "Run {} of agent {} ended without confirming it took it: The provider restarted during the turn. The agent read it with `cagents inbox` meanwhile, so there is no need to send it again.",
                short(run),
                short(agent)
            )
        );
        assert_eq!(lines.len(), 2);
        let receipt = read_sent_line(lines[0]).unwrap();
        assert_eq!(receipt.arrival, Arrival::Read);

        // A run the agent received that has already ended says so, rather
        // than that it started.
        let lines = delivery_lines(&handed(Some(Handoff::Ended {
            agent,
            run,
            reason: "The run ended Cancelled".into(),
        })));
        let lines: Vec<_> = lines.lines().collect();
        assert!(
            lines[0].ends_with("\"Fix login\"; that agent received it as a run, which has ended"),
            "{lines:?}"
        );
        assert_eq!(
            lines[1],
            format!(
                "It ran as run {} of agent {}, which ended without finishing: The run ended Cancelled.",
                short(run),
                short(agent)
            )
        );
        assert_eq!(lines.len(), 2);

        // A message that waits its turn to become a run says what for.
        for (handoff, phrase) in [
            (
                Handoff::Behind { agent },
                "that agent takes it as a run after the messages sent to it earlier",
            ),
            (
                Handoff::NoSlot { agent },
                "every agent slot is taken; that agent takes it as a run once one frees",
            ),
        ] {
            let lines = delivery_lines(&handed(Some(handoff)));
            assert!(lines.ends_with(phrase), "{lines}");
            assert_eq!(lines.lines().count(), 1, "{lines}");
        }
    }

    #[test]
    fn a_transcript_reads_back_an_agent_run_handoff() {
        for (handoff, arrival) in [
            (
                Handoff::Run {
                    agent: cagents::model::AgentId::new(),
                    run: cagents::model::RunId::new(),
                    start: cagents::agent_execution::Start::Sent { resumed: true },
                },
                Arrival::Started,
            ),
            (
                Handoff::Waiting {
                    agent: cagents::model::AgentId::new(),
                    behind: None,
                },
                Arrival::Queued,
            ),
            (
                Handoff::Unknown {
                    agent: cagents::model::AgentId::new(),
                    run: cagents::model::RunId::new(),
                    reason: "The provider restarted".into(),
                },
                Arrival::Unknown,
            ),
            (
                Handoff::Ended {
                    agent: cagents::model::AgentId::new(),
                    run: cagents::model::RunId::new(),
                    reason: "The run ended Failed".into(),
                },
                Arrival::Ended,
            ),
            (
                Handoff::Behind {
                    agent: cagents::model::AgentId::new(),
                },
                Arrival::Behind,
            ),
            (
                Handoff::NoSlot {
                    agent: cagents::model::AgentId::new(),
                },
                Arrival::NoSlot,
            ),
        ] {
            let sent = Sent {
                message: Message {
                    id: cagents::model::MessageId::new(),
                    from: cagents::agent_execution::mailbox::Party::user(),
                    to: cagents::agent_execution::mailbox::Party {
                        lineage: Some(cagents::agent_execution::Lineage(TerminalId::new())),
                        session: None,
                        title: Some("Fix login".into()),
                        device: None,
                    },
                    reply_to: None,
                    body: "hi".into(),
                    wait_until_ms: None,
                    state: cagents::agent_execution::mailbox::State::Pending,
                    created_ms: 0,
                },
                reach: Reach::Conversation,
            };
            let delivery = Delivery {
                sent,
                recipient: None,
                taken: None,
            };
            let receipt = read_sent_line(&sent_line(&delivery, Some(&handoff))).unwrap();
            assert_eq!(receipt.arrival, arrival);
            assert_eq!(receipt.message, short(delivery.sent.message.id));
        }
    }

    #[test]
    fn a_transcript_reads_back_what_the_cli_printed() {
        let mut message = Message {
            id: cagents::model::MessageId::new(),
            from: cagents::agent_execution::mailbox::Party {
                lineage: Some(cagents::agent_execution::Lineage(TerminalId::new())),
                session: None,
                title: Some("Review; then merge".into()),
                device: None,
            },
            to: cagents::agent_execution::mailbox::Party::user(),
            reply_to: None,
            body: "first\n\n  indented\nlast".into(),
            wait_until_ms: None,
            state: cagents::agent_execution::mailbox::State::Delivered,
            created_ms: 0,
        };
        message.to = message.from.clone();
        use cagents::agent_execution::mailbox::{State, Taken};
        for (reach, state, taken, arrival) in [
            (Reach::Conversation, State::Pending, None, Arrival::WhenIdle),
            // The daemon handed it to a conversation before replying, and
            // says how it took it; a daemon from before that said by the
            // message's state.
            (
                Reach::Conversation,
                State::Delivered,
                None,
                Arrival::Prompted,
            ),
            (
                Reach::Conversation,
                State::Delivered,
                Some(Taken::Prompted),
                Arrival::Prompted,
            ),
            (
                Reach::Conversation,
                State::Delivered,
                Some(Taken::Steered),
                Arrival::Steered,
            ),
            (
                Reach::Conversation,
                State::Delivered,
                Some(Taken::NextStep),
                Arrival::NextStep,
            ),
            (
                Reach::Conversation,
                State::Delivered,
                Some(Taken::Unconfirmed),
                Arrival::Handed,
            ),
            (Reach::Inbox, State::Pending, None, Arrival::Inbox),
            (
                Reach::Hooked,
                State::Pending,
                None,
                Arrival::HookedWhenWorking,
            ),
            (Reach::Offline, State::Pending, None, Arrival::NextSession),
        ] {
            let line = sent_line(
                &Delivery {
                    sent: Sent {
                        message: Message {
                            state,
                            ..message.clone()
                        },
                        reach,
                    },
                    recipient: None,
                    taken,
                },
                None,
            );
            let receipt = read_sent_line(&line).expect("reads its own line");
            assert_eq!(receipt.message, short(message.id));
            assert_eq!(receipt.recipient, message.to.label());
            assert_eq!(receipt.arrival, arrival);
        }
        let mut answer = message.clone();
        answer.reply_to = Some(cagents::model::MessageId::new());
        let printed = [message_lines(&message), message_lines(&answer)].join("\n\n");
        let hint = reply_hint("cagents", &[message.clone(), answer.clone()]);
        assert_eq!(hint, "hint: `cagents reply ID MESSAGE` answers one");
        assert_eq!(
            reply_hint("cagents", std::slice::from_ref(&message)),
            format!(
                "hint: `cagents reply {} MESSAGE` answers it",
                short(message.id)
            )
        );
        let read = read_messages(&format!("{printed}\n\n{hint}"));
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].id, short(message.id));
        assert_eq!(read[1].from, message.from.label());
        assert_eq!(read[1].body, "first\n\n  indented\nlast");
    }
}
