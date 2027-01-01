//! What an agent left unfinished when it stopped, as the daemon knows it:
//! facts about the chat, never the agent's own account of its work.
use super::{Deserialize, Provider, Serialize};
use crate::model::TerminalId;

/// The daemon was lost, or told to exit by the system, while the agent or a
/// command it had started was running. So is a provider that ended by itself
/// while only such commands were running.
pub const CUT_OFF: &str = "cut_off";
/// The provider ended by itself while the agent was working.
pub const CRASHED: &str = "crashed";
/// The agent's last turn failed, and nobody asked it to stop. The provider
/// may still be there, ready for another try.
pub const FAILED: &str = "failed";
/// The agent still runs, but the console its pane shows could not reconnect
/// to it, for the reason in [`Fact::detail`]. It has stopped nothing, so
/// nobody marks it as done: opening the pane again reconnects it.
pub const CONSOLE_DISCONNECTED: &str = "console_disconnected";
/// The chat could not start, or not take a message, which is still to be
/// sent. A window tells its own rows of it: only it holds the message.
pub const START_REFUSED: &str = "start_refused";

/// The one thing to know about a chat that has stopped. When several are
/// true the daemon sends the most important.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    /// A stable name for what is unfinished, such as [`CUT_OFF`]. A daemon
    /// may send one its client has no name for; `words` and `unfinished`
    /// are enough to show it.
    pub kind: String,
    /// The fact in a few words, to stand beside the chat's title.
    pub words: String,
    /// Whether the chat counts as not finished. A draft pull request is
    /// worth showing, but people keep drafts on purpose.
    pub unfinished: bool,
    /// When the chat stopped, in Unix milliseconds: for a daemon lost
    /// without notice, the last change it had saved.
    #[serde(default)]
    pub at_ms: Option<u64>,
    /// When the computer started, in Unix milliseconds, where that was after
    /// the chat stopped: nothing the agent had running on it is left. Absent
    /// from a daemon that predates it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restarted_at_ms: Option<u64>,
    /// What there is to say beyond `words`, such as the commands that were
    /// running. From the conversation, so as private as it is.
    #[serde(default)]
    pub detail: Option<String>,
    /// The pull request the fact is about.
    #[serde(default)]
    pub pull_request: Option<u64>,
}

/// A chat and what it left unfinished.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    pub session: TerminalId,
    pub provider: Provider,
    /// The provider's own ID for the conversation, by which a later session
    /// of the same conversation is recognized.
    #[serde(default)]
    pub conversation: Option<String>,
    /// What the chat is called, where its client may have no pane that says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub fact: Fact,
}

impl Chat {
    /// What identifies the fact a person is shown of this chat.
    pub fn seen(&self) -> Seen {
        Seen {
            session: self.session,
            kind: self.fact.kind.clone(),
            at_ms: self.fact.at_ms,
        }
    }
}

/// The fact of a chat that a person saw when they said it is done. Their word
/// can arrive late, as once the daemon is back, and the chat may have stopped
/// again by then: that is another fact, which they have not seen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    pub session: TerminalId,
    /// [`Fact::kind`]. A chat cut off after its turn failed can keep the time
    /// of the failure.
    pub kind: String,
    /// [`Fact::at_ms`].
    #[serde(default)]
    pub at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    /// The person says these chats are done. Their facts go until something
    /// new happens; reading a chat never does this. This can't say which fact
    /// the person saw, so a client sends it only to a daemon that predates
    /// [`Seen`].
    Settle(Vec<TerminalId>),
}

/// The chats left unfinished once the request took effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    #[serde(serialize_with = "crate::agent::for_older::known_entries")]
    pub chats: Vec<Chat>,
    /// Chats whose facts are not all known yet, as after the daemon starts.
    /// Any other chat missing from `chats` left nothing unfinished, or runs an
    /// agent this client predates.
    #[serde(default)]
    pub unchecked: Vec<TerminalId>,
    /// Chats the person settled whose next turn has not started. A session
    /// listing still names the failure of one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<TerminalId>,
    /// Chats that were cut off and wait to go on by themselves, which are not
    /// in `chats`: they leave nobody anything to do. The person can have one
    /// stay stopped with
    /// [`LimitWaitChange::Stop`](crate::terminal_ipc::named::LimitWaitChange::Stop).
    /// None from a daemon that predates it, which would refuse that.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "crate::agent::for_older::known_entries"
    )]
    pub waiting: Vec<Chat>,
    /// Those of `waiting`, by their chat, that go on only once a later version
    /// of cagents is back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_for_newer: Vec<TerminalId>,
}

/// Says that `commands` were still running, each by what it does where the
/// provider said. `None` when there were none.
pub fn still_running(commands: &[String]) -> Option<String> {
    super::running_commands::counted(commands, "was still running", "were still running")
}

/// What [`disconnected_consoles`] begins with, and says of its agents last.
const RECONNECT_FAILED: &str = "Couldn't reconnect the console";
const STILL_RUNNING: &str = "still running.";

/// Says which agents run on without their consoles, by the titles of `chats`,
/// each a [`CONSOLE_DISCONNECTED`] one. `None` when there are none.
pub fn disconnected_consoles(chats: &[Chat]) -> Option<String> {
    /// Agents named before the rest are only counted.
    const NAMED: usize = 3;
    const TITLE_CHARS: usize = 60;
    let named: Vec<_> = chats
        .iter()
        .take(NAMED)
        .map(|chat| match &chat.title {
            Some(title) => format!("“{}”", one_line(title, TITLE_CHARS)),
            None => "an untitled agent".to_owned(),
        })
        .collect();
    let (last, before) = named.split_last()?;
    let more = chats.len() - named.len();
    let agents = match (before, more) {
        ([], _) => last.clone(),
        (before, 0) => format!("{} and {last}", before.join(", ")),
        (_, more) => format!("{} and {more} more", named.join(", ")),
    };
    let (plural, are) = if chats.len() == 1 {
        ("", "is")
    } else {
        ("s", "are")
    };
    Some(format!(
        "{RECONNECT_FAILED}{plural} of {agents}, which {are} {STILL_RUNNING}"
    ))
}

/// The sentence of [`disconnected_consoles`] in `message`, which quotes it.
pub fn quoted_disconnected_consoles(message: &str) -> Option<&str> {
    let said = &message[message.find(RECONNECT_FAILED)?..];
    let end = said.find(STILL_RUNNING)? + STILL_RUNNING.len();
    Some(&said[..end])
}

/// `text` on one line, cut after `limit` characters.
pub fn one_line(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", line[..end].trim_end()),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A window that predates it reads the rest, and a daemon that does sends
    /// none.
    #[test]
    fn chats_that_wait_to_go_on_are_left_out_where_there_are_none() {
        let none = serde_json::to_value(Reply::default()).unwrap();
        assert!(none.get("waiting").is_none(), "{none}");
        assert_eq!(
            serde_json::from_value::<Reply>(none).unwrap(),
            Reply::default()
        );
    }

    #[test]
    fn agents_without_their_consoles_are_named() {
        let chat = |title: Option<&str>| Chat {
            session: TerminalId::new(),
            provider: Provider::Claude,
            conversation: None,
            title: title.map(str::to_owned),
            fact: Fact {
                kind: CONSOLE_DISCONNECTED.into(),
                words: "console disconnected".into(),
                unfinished: false,
                at_ms: None,
                detail: None,
                restarted_at_ms: None,
                pull_request: None,
            },
        };
        let said = |titles: &[Option<&str>]| {
            disconnected_consoles(&titles.iter().map(|&title| chat(title)).collect::<Vec<_>>())
        };
        assert_eq!(said(&[]), None);
        let one = said(&[Some("Fix\nsign-in")]).unwrap();
        assert_eq!(
            one,
            "Couldn't reconnect the console of “Fix sign-in”, which is still running."
        );
        assert_eq!(
            said(&[None]).unwrap(),
            "Couldn't reconnect the console of an untitled agent, which is still running."
        );
        assert_eq!(
            said(&[Some("A"), Some("B")]).unwrap(),
            "Couldn't reconnect the consoles of “A” and “B”, which are still running."
        );
        assert_eq!(
            said(&[Some("A"), Some("B"), Some("C"), None, None]).unwrap(),
            "Couldn't reconnect the consoles of “A”, “B”, “C” and 2 more, which are still running."
        );
        assert_eq!(
            quoted_disconnected_consoles(&format!("Missing 1. {one} Why: it is still running.")),
            Some(one.as_str())
        );
        assert_eq!(quoted_disconnected_consoles("Missing 1."), None);
        assert_eq!(one_line("a long title", 6), "a long…");
    }

    #[test]
    fn what_was_still_running_is_said_in_the_past() {
        let said = |commands: &[&str]| {
            still_running(&commands.iter().map(|&c| c.to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(said(&[]), None);
        assert_eq!(
            said(&["Run host tests"]).as_deref(),
            Some("1 command was still running: Run host tests")
        );
        assert_eq!(
            said(&["Run host tests", "Build"]).as_deref(),
            Some("2 commands were still running: Run host tests, Build")
        );
    }

    /// A daemon can send a fact, and fields of it, that its client has no
    /// name for.
    #[test]
    fn a_later_daemons_fact_still_reads() {
        let reply: Reply = serde_json::from_str(
            r#"{"chats":[{"session":"00000000-0000-0000-0000-000000000001","provider":"Claude",
            "fact":{"kind":"behind","words":"behind main","unfinished":false,"new":1}}],"later":true}"#,
        )
        .unwrap();
        assert_eq!(reply.chats[0].fact.words, "behind main");
        assert!(!reply.chats[0].fact.unfinished);
        assert_eq!(reply.chats[0].conversation, None);
    }
}
