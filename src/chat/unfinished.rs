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
    pub fact: Fact,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    Read,
    /// The person says these chats are done. Their facts go until something
    /// new happens; reading a chat never does this.
    Settle(Vec<TerminalId>),
}

/// The chats left unfinished once the request took effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub chats: Vec<Chat>,
    /// Chats whose facts are not all known yet, as after the daemon starts.
    /// Any other chat missing from `chats` left nothing unfinished.
    #[serde(default)]
    pub unchecked: Vec<TerminalId>,
    /// Chats the person settled whose next turn has not started. A session
    /// listing still names the failure of one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled: Vec<TerminalId>,
}

/// Commands named in [`Fact::detail`] before the rest are only counted.
const NAMED: usize = 3;

/// Says that `commands` were still running, each by what it does where the
/// provider said. `None` when there were none.
pub fn still_running(commands: &[String]) -> Option<String> {
    let count = match commands.len() {
        0 => return None,
        1 => "1 command was still running".to_owned(),
        count => format!("{count} commands were still running"),
    };
    let named: Vec<&str> = commands
        .iter()
        .map(String::as_str)
        .filter(|command| !command.is_empty())
        .take(NAMED)
        .collect();
    if named.is_empty() {
        return Some(count);
    }
    let more = match commands.len() - named.len() {
        0 => String::new(),
        more => format!(", and {more} more"),
    };
    Some(format!("{count}: {}{more}", named.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_commands_are_named_by_what_they_do_and_the_rest_counted() {
        let said = |commands: &[&str]| {
            still_running(&commands.iter().map(|&c| c.to_owned()).collect::<Vec<_>>())
        };
        assert_eq!(said(&[]), None);
        assert_eq!(
            said(&["Run host tests"]).as_deref(),
            Some("1 command was still running: Run host tests")
        );
        assert_eq!(
            said(&["Run host tests", ""]).as_deref(),
            Some("2 commands were still running: Run host tests, and 1 more")
        );
        assert_eq!(said(&[""]).as_deref(), Some("1 command was still running"));
        assert_eq!(
            said(&["A", "B", "C", "D", "E"]).as_deref(),
            Some("5 commands were still running: A, B, C, and 2 more")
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
