//! The commands agents run in the background, which end with their provider:
//! what stopping the daemon or a conversation would lose besides its turn.
use super::{Deserialize, Serialize};
use crate::model::TerminalId;

/// A chat and the commands it runs in the background, each by what it does;
/// empty where the provider did not say. Never a watcher, which the provider
/// marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Running {
    pub session: TerminalId,
    pub commands: Vec<String>,
}

/// Commands named before the rest are only counted.
const NAMED: usize = 3;

/// Says that `commands` will stop, for a confirmation that stops them. `None`
/// when there are none.
pub fn will_stop<S: AsRef<str>>(commands: &[S]) -> Option<String> {
    counted(commands, "will stop", "will stop")
}

/// Counts `commands` followed by `one` or `many`, then names the first few.
/// An agent wrote the names, and a terminal may print them just above a
/// question, so what would steer one is left out.
pub(super) fn counted<S: AsRef<str>>(commands: &[S], one: &str, many: &str) -> Option<String> {
    let count = match commands.len() {
        0 => return None,
        1 => format!("1 command {one}"),
        count => format!("{count} commands {many}"),
    };
    let named: Vec<String> = commands
        .iter()
        .map(|command| command.as_ref().replace(char::is_control, " "))
        .filter(|command| !command.trim().is_empty())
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
    fn commands_are_named_by_what_they_do_and_the_rest_counted() {
        assert_eq!(will_stop::<&str>(&[]), None);
        assert_eq!(
            will_stop(&["Run host tests"]).as_deref(),
            Some("1 command will stop: Run host tests")
        );
        assert_eq!(
            will_stop(&["Run host tests", ""]).as_deref(),
            Some("2 commands will stop: Run host tests, and 1 more")
        );
        assert_eq!(will_stop(&[""]).as_deref(), Some("1 command will stop"));
        assert_eq!(
            will_stop(&["A", "B", "C", "D", "E"]).as_deref(),
            Some("5 commands will stop: A, B, C, and 2 more")
        );
        assert_eq!(
            will_stop(&["Build\u{1b}[2K\rall"]).as_deref(),
            Some("1 command will stop: Build [2K all")
        );
    }
}
