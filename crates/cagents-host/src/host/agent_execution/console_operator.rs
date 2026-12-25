//! Tells the person at an agent's console from an agent acting through it.
//!
//! A console holds the same session token as the agent it shows, which the
//! agent's provider and everything it runs inherit, so the token can't say
//! which of them asks. The kernel can: the console is the process that this
//! console terminal's holder started, by its pid and start time, which the
//! holder's record keeps across daemons. Whoever else presents the token acts
//! as the agent. This proves the process, whatever its version, so the person
//! at an older console may do as much as at a new one.
//!
//! What the console process sends is what was typed in its terminal, and an
//! agent with full access may type there too. The daemon sees who writes each
//! input, but not how the terminal edits a line. So it doesn't guess: once an
//! agent has written, every line is that agent's until the console has taken
//! all that was typed by then, and so is the next command it sends, whose line
//! may have begun with what the agent wrote. The commands after that began
//! later, and are the person's. A terminal can also hold several of the
//! console's lines back as one of its own, so if anyone wrote a newline by
//! then, this is done twice.
use super::super::{
    device_trust,
    state::{ClientId, SharedHost},
};
use crate::{
    agent::Provider,
    agent_execution::Authority,
    chat,
    daemon::holder_registry::Process,
    model::{AgentId, TerminalId},
    process::shell_quote,
    terminal::{KeyInput, KeyModifiers, TerminalKey},
};

/// What an agent may answer, as with `cagents agent answer`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::host) struct Rights {
    /// It is asked before it acts itself, so it may only refuse.
    pub(super) limited: bool,
    /// A session of a linked computer, which keeps nothing here for later chats.
    pub(super) linked: bool,
}

impl Rights {
    pub(super) fn of(host: &SharedHost, authority: &Authority) -> Self {
        let ceiling = super::caller_ceiling(host, authority);
        Self {
            limited: !matches!(ceiling, Ok(Some(ceiling)) if ceiling.may_approve()),
            linked: device_trust::is_peer_capability(authority),
        }
    }

    /// What both may answer, for a line more than one agent wrote in.
    fn merged(one: Option<Self>, other: Option<Self>) -> Option<Self> {
        let (Some(first), Some(second)) = (one, other) else {
            return one.or(other);
        };
        Some(Self {
            limited: first.limited || second.limited,
            linked: first.linked || second.linked,
        })
    }
}

/// How often a console asks for news, at the least, before it has surely taken
/// what was typed. It asks before it takes each line and then waits a quarter
/// of a second for one, so these allow for a line on its way from the terminal
/// to it, or a question asked again. Only a computer that holds up that one
/// thread of the console for all of them could outlast them.
const SETTLING_READS: usize = 3;
/// The same for a console that ran before this daemon, about a minute, and how
/// many newlines are taken to be held back there, as neither is known.
const ADOPTED_READS: usize = 256;
/// How many characters a terminal holds back at the most until a line ends.
const TERMINAL_LINE: usize = 4096;
/// How many lines can wait at the most once the terminal has all input, as
/// each takes a byte: 64 KiB in the kernel's buffer and the 2 KiB write that
/// may overrun it, 4 KiB in the terminal, and in the console 8 KiB and a few
/// lines it has read. The terminal drops the rest of a longer input.
const WAITING_LINES: usize = 80_000;

/// Whether an agent typed what a console sends next.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::host) struct Typing {
    /// What the agents may answer that typed, until the person's own lines
    /// are sure to be theirs.
    agents: Option<Rights>,
    /// The same for those that typed before that.
    earlier: Option<Rights>,
    /// How many lines the console hasn't taken yet. Reads that find none lower
    /// it too, so it leaves out what the terminal held back meanwhile: only
    /// with `newlines` is it the most that can be there.
    lines: usize,
    /// How many newlines anyone typed, each of which may end a line for the
    /// console that the terminal still holds back.
    newlines: usize,
    /// Those of them typed before `reads` was last set.
    before: usize,
    /// How often it still asks for news before it has surely taken all that
    /// was typed when an agent last wrote, or a command last settled that.
    reads: usize,
    /// Inputs that are being handed to the terminal.
    arriving: usize,
    /// The connection the console last asked for news on.
    reader: Option<ClientId>,
}

impl Typing {
    /// In a console that ran under another daemon, an agent may have typed.
    /// Only one with full access can have.
    pub(in crate::host) fn starting(adopted: bool) -> Self {
        let unknown = if adopted { ADOPTED_READS } else { 0 };
        Self {
            agents: adopted.then_some(Rights {
                limited: false,
                linked: true,
            }),
            newlines: unknown,
            before: unknown,
            reads: unknown,
            ..Self::default()
        }
    }

    /// `agent`, or the person, is about to type.
    fn arriving(&mut self, agent: Option<Rights>, ends: Ends) {
        self.arriving += 1;
        self.wait_for(ends.lines);
        self.newlines = self.newlines.saturating_add(ends.newlines);
        if agent.is_some() {
            self.agents = Rights::merged(self.agents, agent);
            self.before = self.newlines;
            self.count_reads();
        }
    }

    /// Has the console take everything typed so far, even if the terminal lets
    /// go only now of what it holds back.
    fn count_reads(&mut self) {
        self.reads = self.lines + self.newlines.min(TERMINAL_LINE) + SETTLING_READS;
    }

    /// The console has `lines` more to take.
    fn wait_for(&mut self, lines: usize) {
        self.lines = self.lines.saturating_add(lines).min(WAITING_LINES);
    }

    fn arrived(&mut self) {
        self.arriving = self.arriving.saturating_sub(1);
    }

    /// The console asks for news as `client`, after which it takes a line if
    /// there is one. `written` says whether the terminal has all input
    /// accepted for it.
    fn read(&mut self, client: ClientId, written: bool) {
        self.reader = Some(client);
        if written && self.arriving == 0 {
            self.lines = self.lines.saturating_sub(1);
            self.reads = self.reads.saturating_sub(1);
        }
    }

    /// The console sends what a line said as `client`. Returns what the agents
    /// may answer that may have typed in it.
    pub(super) fn command(&mut self, client: ClientId) -> Option<Rights> {
        // One sent before the console connected anew comes late: its line was
        // typed earlier, and says nothing of those typed since.
        if self.reader != Some(client) {
            return Rights::merged(self.agents, self.earlier);
        }
        let agents = self.agents;
        if self.reads == 0 {
            // Everything the console got before the reads were counted was
            // taken since, so this line ended later, and with that the
            // terminal holds back nothing typed before. What it did hold back
            // may be as many lines as there were newlines, which come first.
            let released = std::mem::take(&mut self.before);
            self.newlines -= released;
            self.wait_for(released.min(TERMINAL_LINE));
            if released == 0 {
                self.earlier = Rights::merged(self.earlier, agents);
                self.agents = None;
            }
            if self.agents.is_none() {
                // Only so that the person's newlines don't add up until an
                // agent types.
                self.before = self.newlines;
            }
            self.count_reads();
        }
        agents
    }
}

/// How many lines an input ends at the most, whatever the terminal makes of it.
#[derive(Clone, Copy, Debug)]
pub(in crate::host) struct Ends {
    lines: usize,
    /// Those that end one for the console, even where the terminal takes them
    /// as a character of its own line. A return doesn't.
    newlines: usize,
}

impl Ends {
    pub(in crate::host) fn bytes(bytes: &[u8]) -> Self {
        let count = |end: u8| bytes.iter().filter(|byte| **byte == end).count();
        let newlines = count(b'\n');
        Self {
            lines: count(b'\r') + newlines,
            newlines,
        }
    }

    /// The terminal may turn either end of a pasted line into the other.
    pub(in crate::host) fn paste(text: &str) -> Self {
        let lines = Self::bytes(text.as_bytes()).lines;
        Self {
            lines,
            newlines: lines,
        }
    }

    /// Any key but a plain character may be sent as a line's end, and Enter
    /// is sent as a return.
    pub(in crate::host) fn key(input: &KeyInput) -> Self {
        let modifiers = input.modifiers;
        let text = input.text.as_deref().unwrap_or_default();
        let special = modifiers.control
            || modifiers.alt
            || modifiers.super_key
            || text.contains(char::is_control)
            || input.unshifted_codepoint.is_some_and(char::is_control);
        let plain =
            !special && matches!(input.key, TerminalKey::Character(typed) if !typed.is_control());
        let text = Self::bytes(text.as_bytes());
        let enter = matches!(input.key, TerminalKey::Enter) && modifiers == KeyModifiers::default();
        Self {
            lines: usize::from(!plain) + text.lines,
            newlines: usize::from(!plain && !enter) + text.newlines,
        }
    }
}

/// Types in `terminal` for `client` with `send`, and notes who did. It
/// matters only in an agent's console.
pub(in crate::host) fn typing<T>(
    host: &SharedHost,
    client: ClientId,
    terminal: TerminalId,
    ends: Ends,
    send: impl FnOnce() -> T,
) -> T {
    if !host.presentation().is_console(terminal) {
        return send();
    }
    let agent = host
        .client_standing()
        .authority(client)
        .map(|authority| Rights::of(host, &authority));
    host.presentation()
        .with_console(terminal, |_, typing| typing.arriving(agent, ends));
    let sent = send();
    host.presentation()
        .with_console(terminal, |_, typing| typing.arrived());
    sent
}

/// Who asks something of an agent through its console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Operator {
    /// The person, who alone typed in the console.
    Person,
    /// An agent, which may have typed what the console sends.
    Typist(Rights),
    /// A process with the console's token that isn't the console: the agent.
    Caller(Rights),
}

/// Why an agent's answer isn't taken as the person's would be.
pub(super) struct Withheld {
    pub(super) refusal: String,
    /// It may still turn the request down.
    pub(super) may_decline: bool,
}

impl Operator {
    /// Who asks with `authority` through the console `console`. `peer` is the
    /// connection with the process the kernel names for it, and `reads`
    /// whether it asks for news.
    pub(super) fn of(
        host: &SharedHost,
        authority: &Authority,
        console: TerminalId,
        peer: Option<(ClientId, Process)>,
        reads: bool,
    ) -> Self {
        let typed = peer.and_then(|(client, process)| {
            host.presentation()
                .with_console(console, |worker, typing| {
                    let started = worker.holder_identity()?;
                    (started.root == process).then(|| {
                        if reads {
                            typing.read(client, worker.input_written());
                            None
                        } else {
                            typing.command(client)
                        }
                    })
                })
                .flatten()
        });
        match typed {
            Some(None) => Self::Person,
            Some(Some(rights)) => Self::Typist(rights),
            None => Self::Caller(Rights::of(host, authority)),
        }
    }

    /// Why this answer to `request` isn't the operator's to give, or `None`
    /// if it is, as each answer is the person's.
    pub(super) fn withheld(
        self,
        agent: AgentId,
        provider: Provider,
        request: &chat::Request,
        choice: &chat::Choice,
    ) -> Option<Withheld> {
        let rights = self.rights()?;
        let lasts = rights.linked && crate::automations::prompts::outlasts_chat(choice);
        let why = if lasts {
            "A session of another computer can't give an answer that is kept for later chats here."
                .to_owned()
        } else if rights.limited {
            "An agent without full access may only refuse this request.".to_owned()
        } else if request.is_unread() {
            "cagents can't read everything this request says, so an agent may only refuse it."
                .to_owned()
        } else if request.is_marked_for_a_person() {
            format!(
                "{} marks this request for a person, so an agent may only refuse it.",
                provider.label()
            )
        } else {
            return None;
        };
        let instead = match self {
            Self::Typist(_) => "To answer it yourself, send this again in a moment, or run",
            _ => "The person can answer it in the agent's pane in cagents, or run",
        };
        Some(Withheld {
            refusal: format!(
                "{} {why} {instead} `cagents agent answer {agent} {} {}` outside an agent's session.",
                self.counts_as_agent(),
                shell_quote(&request.id),
                shell_quote(&choice.id),
            ),
            may_decline: !lasts,
        })
    }

    /// Why the operator may not choose what the agent does without asking.
    pub(super) fn mode_withheld(self) -> Option<String> {
        self.rights().filter(|rights| rights.limited).map(|_| {
            format!(
                "{} An agent without full access can't change its permission mode. Ask the person to change it in cagents.",
                self.counts_as_agent()
            )
        })
    }

    fn rights(self) -> Option<Rights> {
        match self {
            Self::Person => None,
            Self::Typist(rights) | Self::Caller(rights) => Some(rights),
        }
    }

    fn counts_as_agent(self) -> &'static str {
        match self {
            Self::Caller(_) => {
                "This doesn't come from the console cagents opened, so it counts as the agent's."
            }
            _ => {
                "An agent may have typed in this console before this, so it counts as the agent's."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{KeyAction, ModifierKey};
    use std::collections::{HashSet, VecDeque};

    const FULL: Rights = Rights {
        limited: false,
        linked: false,
    };
    /// The console's connection.
    const CONSOLE: ClientId = 7;

    /// Types as a client does, and the terminal has it at once.
    fn typed(typing: &mut Typing, agent: Option<Rights>, ends: Ends) {
        typing.arriving(agent, ends);
        typing.arrived();
    }

    fn reads(typing: &mut Typing, count: usize) {
        for _ in 0..count {
            typing.read(CONSOLE, true);
        }
    }

    /// What the console sends for the next line it takes.
    fn sends(typing: &mut Typing) -> Option<Rights> {
        reads(typing, 1);
        typing.command(CONSOLE)
    }

    fn pressed(key: TerminalKey, action: KeyAction, text: Option<&str>) -> KeyInput {
        KeyInput {
            action,
            key,
            modifiers: KeyModifiers::default(),
            text: text.map(str::to_owned),
            unshifted_codepoint: None,
        }
    }

    fn with_control(typed: char) -> Ends {
        let mut input = pressed(TerminalKey::Character(typed), KeyAction::Tap, None);
        input.modifiers.control = true;
        Ends::key(&input)
    }

    #[test]
    fn what_an_agent_left_on_a_line_makes_it_the_agents() {
        let bytes = Ends::bytes;
        let enter = Ends::key(&pressed(TerminalKey::Enter, KeyAction::Tap, None));
        let shift = |action| {
            let key = TerminalKey::Modifier(ModifierKey::ShiftLeft);
            Ends::key(&pressed(key, action, Some("/answer ask allow")))
        };
        // However the terminal takes these, each may leave the line open.
        let left = [
            vec![bytes(b"/answer ask allow")],
            vec![bytes(b"/answer ask allow\x04")],
            vec![bytes(b"/answer ask allow\x16\r")],
            vec![bytes(b"/answer ask allow\x16"), bytes(b"\r")],
            vec![bytes(b"/answer ask allow"), with_control('v'), enter],
            vec![bytes(b"/answer ask allow"), with_control('d')],
            vec![shift(KeyAction::Press)],
            vec![shift(KeyAction::Release)],
        ];
        for inputs in left {
            let mut typing = Typing::starting(false);
            for ends in &inputs {
                typed(&mut typing, Some(FULL), *ends);
            }
            reads(&mut typing, 20);
            // The person's Enter ends that line.
            typed(&mut typing, None, bytes(b"\r"));
            assert_eq!(sends(&mut typing), Some(FULL), "{inputs:?}");
            // Sent again, it is theirs, at the latest the time after.
            reads(&mut typing, 20);
            if sends(&mut typing).is_some() {
                assert_eq!(sends(&mut typing), None, "{inputs:?}");
            }
        }
    }

    /// A newline that the terminal took as a character of its line still ends
    /// one for the console, which gets both at once.
    #[test]
    fn every_line_the_terminal_held_back_is_the_agents() {
        for (left, held) in [
            (&b"go on\x16\n/answer ask allow"[..], 2),
            (
                &b"go on\x16\ngo on\x16\ngo on\x16\n/answer ask allow"[..],
                4,
            ),
        ] {
            let mut typing = Typing::starting(false);
            typed(&mut typing, Some(FULL), Ends::bytes(left));
            reads(&mut typing, 20);
            typed(&mut typing, None, Ends::bytes(b"\r"));
            for _ in 0..held {
                assert_eq!(sends(&mut typing), Some(FULL));
            }
            // Once those are surely taken, one more counts as the agent's,
            // and that is the last.
            reads(&mut typing, 20);
            assert_eq!(sends(&mut typing), Some(FULL));
            assert_eq!(sends(&mut typing), None);
        }
    }

    /// The person's newline can hold the line open that an agent types in.
    #[test]
    fn a_newline_the_person_typed_holds_lines_back_too() {
        let inputs: [&[(Option<Rights>, &[u8])]; 2] = [
            &[
                (Some(FULL), b"go on\x16"),
                (None, b"\n"),
                (Some(FULL), b"/answer ask allow"),
            ],
            &[(None, b"go on\x16\n"), (Some(FULL), b"/answer ask allow")],
        ];
        for inputs in inputs {
            let mut typing = Typing::starting(false);
            for (agent, bytes) in inputs {
                typed(&mut typing, *agent, Ends::bytes(bytes));
            }
            reads(&mut typing, 20);
            typed(&mut typing, None, Ends::bytes(b"\r"));
            assert_eq!(sends(&mut typing), Some(FULL));
            assert_eq!(sends(&mut typing), Some(FULL));
            reads(&mut typing, 20);
            assert_eq!(sends(&mut typing), Some(FULL));
            assert_eq!(sends(&mut typing), None);
        }
    }

    /// A console and its terminal, in which a line is whether an agent typed
    /// in it or let it go.
    #[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
    struct Console {
        typing: Typing,
        /// What the terminal holds back, the last of them still open.
        open: Vec<bool>,
        /// The terminal takes the next character as it is.
        literal: bool,
        waiting: VecDeque<bool>,
        /// The line the console took and has yet to send.
        taken: Option<bool>,
        inputs: usize,
        missed: usize,
    }

    impl Console {
        fn types(&mut self, agent: bool, input: &[u8]) {
            self.inputs += 1;
            typed(&mut self.typing, agent.then_some(FULL), Ends::bytes(input));
            for byte in input {
                let line = self.open.pop().unwrap_or_default() || agent;
                self.open.push(line);
                match (*byte, std::mem::take(&mut self.literal)) {
                    (b'\n', true) => self.open.push(false),
                    (0x16, false) => self.literal = true,
                    (b'\r' | b'\n', false) => {
                        let let_go = self.open.drain(..).map(|line| line || agent);
                        self.waiting.extend(let_go);
                    }
                    _ => {}
                }
            }
        }
    }

    /// Tries every order of up to four inputs, with any number of reads and
    /// commands between them.
    #[test]
    fn no_order_of_inputs_makes_an_agents_line_the_persons() {
        const INPUTS: [(bool, &[u8]); 6] = [
            (true, b"a"),
            (true, b"a\x16\na"),
            (true, b"\ra\x16\na"),
            (false, b"\r"),
            (false, b"\n"),
            (false, b"p\x16\n"),
        ];
        let mut left = vec![Console::default()];
        let mut seen = HashSet::new();
        while let Some(console) = left.pop() {
            if !seen.insert(console.clone()) {
                continue;
            }
            if console.inputs < 4 {
                for (agent, input) in INPUTS {
                    let mut next = console.clone();
                    next.types(agent, input);
                    left.push(next);
                }
            }
            let mut next = console.clone();
            if let Some(agents) = next.taken.take() {
                // It may have been no command.
                left.push(next.clone());
                let sent = next.typing.command(CONSOLE);
                assert!(sent.is_some() || !agents, "{console:?}");
            } else {
                next.typing.read(CONSOLE, true);
                // The line may still be on its way, as often as is allowed for.
                if next.missed < SETTLING_READS - 1 && !next.waiting.is_empty() {
                    let mut late = next.clone();
                    late.missed += 1;
                    left.push(late);
                }
                next.taken = next.waiting.pop_front();
            }
            left.push(next);

            // Once agents stop, the third command is the person's at the latest.
            let mut typing = console.typing;
            for _ in 0..2 {
                reads(&mut typing, 30);
                typing.command(CONSOLE);
            }
            reads(&mut typing, 30);
            assert_eq!(typing.command(CONSOLE), None);
        }
    }

    /// The person's newline is still held back when a line before it settles.
    #[test]
    fn a_line_settles_only_the_newlines_typed_before_it_ended() {
        let mut typing = Typing::starting(false);
        typed(&mut typing, Some(FULL), Ends::bytes(b"go on"));
        reads(&mut typing, SETTLING_READS);
        typed(&mut typing, None, Ends::bytes(b"\r"));
        reads(&mut typing, 1);
        typed(&mut typing, None, Ends::bytes(b"mine\x16\n"));
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        reads(&mut typing, 20);
        typed(&mut typing, Some(FULL), Ends::bytes(b"/answer ask allow"));
        reads(&mut typing, 20);
        typed(&mut typing, None, Ends::bytes(b"\r"));
        assert_eq!(sends(&mut typing), Some(FULL));
        assert_eq!(sends(&mut typing), Some(FULL));
    }

    #[test]
    fn the_persons_newlines_cost_nothing_and_do_not_add_up() {
        let mut typing = Typing::starting(false);
        typed(&mut typing, None, Ends::bytes(&b"mine\n".repeat(50)));
        for _ in 0..3 {
            assert_eq!(sends(&mut typing), None);
            reads(&mut typing, 200);
        }
        // An agent that types later makes only one line its own.
        typed(&mut typing, Some(FULL), Ends::bytes(b"/answer ask allow"));
        reads(&mut typing, SETTLING_READS);
        typed(&mut typing, None, Ends::bytes(b"\r"));
        assert_eq!(sends(&mut typing), Some(FULL));
        assert_eq!(sends(&mut typing), None);
    }

    /// Lines an agent types wait behind those the terminal just let go.
    #[test]
    fn lines_behind_those_held_back_are_still_the_agents() {
        let mut typing = Typing::starting(false);
        typed(
            &mut typing,
            Some(FULL),
            Ends::bytes(&b"go on\x16\n".repeat(5)),
        );
        reads(&mut typing, 20);
        typed(&mut typing, None, Ends::bytes(b"\r"));
        assert_eq!(sends(&mut typing), Some(FULL));
        let more = b"/answer ask allow\r".repeat(10);
        typed(&mut typing, Some(FULL), Ends::bytes(&more));
        for _ in 0..15 {
            assert_eq!(sends(&mut typing), Some(FULL));
        }
        reads(&mut typing, 20);
        assert_eq!(sends(&mut typing), Some(FULL));
        assert_eq!(sends(&mut typing), None);
    }

    /// An input of a megabyte counts for no more than the terminal can hold.
    #[test]
    fn many_newlines_keep_the_person_waiting_only_so_long() {
        let mut typing = Typing::starting(false);
        let input = b"\x16\n".repeat(512 * 1024);
        typed(&mut typing, Some(FULL), Ends::bytes(&input));
        reads(&mut typing, WAITING_LINES + TERMINAL_LINE + SETTLING_READS);
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        reads(&mut typing, TERMINAL_LINE + SETTLING_READS);
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        assert_eq!(typing.command(CONSOLE), None);
    }

    #[test]
    fn an_agents_line_behind_the_persons_is_still_the_agents() {
        let mut typing = Typing::starting(false);
        typed(&mut typing, None, Ends::bytes(&b"mine\r".repeat(10)));
        typed(&mut typing, Some(FULL), Ends::bytes(b"/answer ask allow\r"));
        for _ in 0..11 {
            assert_eq!(sends(&mut typing), Some(FULL));
        }
        // Another agent's line is what both may answer.
        let linked = Rights {
            linked: true,
            ..FULL
        };
        typed(&mut typing, Some(linked), Ends::bytes(b"\r"));
        assert_eq!(sends(&mut typing), Some(linked));
        reads(&mut typing, SETTLING_READS);
        assert_eq!(typing.command(CONSOLE), Some(linked));
        assert_eq!(typing.command(CONSOLE), None);
    }

    #[test]
    fn input_that_the_terminal_has_not_got_does_not_settle() {
        let mut typing = Typing::starting(false);
        typing.arriving(Some(FULL), Ends::bytes(b"\r"));
        reads(&mut typing, 20);
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        typing.arrived();
        for _ in 0..20 {
            typing.read(CONSOLE, false);
        }
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        reads(&mut typing, 1 + SETTLING_READS);
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        assert_eq!(typing.command(CONSOLE), None);
    }

    /// A command that timed out and arrives after the console connected anew
    /// settles nothing, and is still the agent's once the rest is settled.
    #[test]
    fn a_command_of_an_earlier_connection_settles_nothing() {
        const EARLIER: ClientId = 6;
        let mut typing = Typing::starting(false);
        typing.read(EARLIER, true);
        typed(&mut typing, Some(FULL), Ends::bytes(b"/answer ask allow\r"));
        reads(&mut typing, 20);
        assert_eq!(typing.command(EARLIER), Some(FULL));
        assert_eq!(typing.command(CONSOLE), Some(FULL));
        assert_eq!(typing.command(CONSOLE), None);
        assert_eq!(typing.command(EARLIER), Some(FULL));
        assert_eq!(typing.command(CONSOLE), None);
    }

    #[test]
    fn a_console_of_an_earlier_daemon_starts_unsettled() {
        let mut typing = Typing::starting(true);
        reads(&mut typing, 20);
        assert!(typing.command(CONSOLE).is_some_and(|rights| rights.linked));
        reads(&mut typing, ADOPTED_READS);
        // This line may have let go of others held back since before.
        assert!(typing.command(CONSOLE).is_some());
        reads(&mut typing, ADOPTED_READS);
        assert!(typing.command(CONSOLE).is_some());
        reads(&mut typing, SETTLING_READS);
        assert!(typing.command(CONSOLE).is_some());
        assert_eq!(typing.command(CONSOLE), None);
    }

    #[test]
    fn a_console_no_agent_typed_in_is_the_persons() {
        let mut typing = Typing::starting(false);
        typed(&mut typing, None, Ends::bytes(b"1\n2\n3\n"));
        assert_eq!(sends(&mut typing), None);
        typing.read(CONSOLE, false);
        assert_eq!(typing.command(CONSOLE), None);
        assert_eq!(typing.command(CONSOLE + 1), None);
    }

    #[test]
    fn only_a_plain_character_ends_no_line() {
        let plain = pressed(TerminalKey::Character('m'), KeyAction::Tap, Some("m"));
        let ends = |change: fn(&mut KeyInput)| {
            let mut input = plain.clone();
            change(&mut input);
            let ends = Ends::key(&input);
            (ends.lines, ends.newlines)
        };
        assert_eq!(ends(|_| {}), (0, 0));
        assert_eq!(ends(|input| input.unshifted_codepoint = Some('m')), (0, 0));
        let changes: [fn(&mut KeyInput); 6] = [
            |input| input.modifiers.control = true,
            |input| input.modifiers.alt = true,
            |input| input.modifiers.super_key = true,
            |input| input.unshifted_codepoint = Some('\r'),
            |input| input.text = Some("\u{1b}".into()),
            |input| input.key = TerminalKey::Character('\r'),
        ];
        for change in changes {
            assert_eq!(ends(change), (1, 1));
        }
        // Enter is a return, which ends no line that the terminal holds back.
        assert_eq!(ends(|input| input.key = TerminalKey::Enter), (1, 0));
        assert_eq!(ends(|input| input.text = Some("a\nb\r".into())), (3, 2));
    }
}
