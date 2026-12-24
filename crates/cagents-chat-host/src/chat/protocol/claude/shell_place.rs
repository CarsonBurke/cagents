//! Where Claude's Bash runs a command.
//!
//! Claude Code keeps one shell folder between the main agent's Bash calls, so
//! a `cd` in one moves the next, and a permission request doesn't say where
//! its command would run. This follows the calls that may have moved it, to
//! say so of a command whose folder isn't known.

use super::*;
use crate::chat::subject::{FOLDER_MOVED, FOLDER_OF_SUBAGENT};

/// The calls of this process that may have moved its shell.
#[derive(Debug, Default)]
pub(super) struct ShellPlace {
    /// The first of them.
    first: Option<String>,
    /// Whether another has since.
    again: bool,
}

impl ShellPlace {
    /// Notes the main agent's call `id`, which may be reported more than once.
    pub(super) fn saw(&mut self, id: &str, name: &str, input: &Value, own: &Path) {
        let moves = match name {
            "Bash" => may_move(string(input, "command"), own),
            "EnterWorktree" | "ExitWorktree" => true,
            _ => false,
        };
        if !moves {
            return;
        }
        match &self.first {
            Some(first) => self.again |= first != id,
            None => self.first = Some(id.to_owned()),
        }
    }

    /// What isn't known of where the Bash call a permission `request` asks
    /// about would run, or `None` when its command says, or the shell is
    /// still in the session's own folder.
    pub(super) fn unsaid(&self, request: &Value) -> Option<&'static str> {
        if string(request, "tool_name") != "Bash"
            || says_where(string(&request["input"], "command"))
        {
            return None;
        }
        if !string(request, "agent_id").is_empty() {
            return Some(FOLDER_OF_SUBAGENT);
        }
        let own = string(request, "tool_use_id");
        let moved = self.again || self.first.as_deref().is_some_and(|first| first != own);
        moved.then_some(FOLDER_MOVED)
    }
}

/// Whether `command` opens by going to a folder it names in full, and runs
/// all the rest only once there: after `;`, `||`, `&` or a line break, a
/// part would run even if going there failed.
fn says_where(command: &str) -> bool {
    let Some(rest) = command.trim_start().strip_prefix("cd /") else {
        return false;
    };
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (folder, then) = rest.split_at(end);
    let literal = |character: char| {
        character.is_alphanumeric() || matches!(character, '/' | '.' | '_' | '-' | '+' | '@')
    };
    let Some(then) = then.trim_start().strip_prefix("&&") else {
        return false;
    };
    // Read as characters, so one in quotes counts too.
    let gated = !then
        .trim_end()
        .replace("&&", " ")
        .contains([';', '&', '\n'])
        && !then.contains("||");
    folder.chars().all(literal) && gated
}

/// Whether `command` may leave the shell in a folder other than `own`. It is
/// read as words, not as a shell would, so it errs towards yes.
fn may_move(command: &str, own: &Path) -> bool {
    const MOVERS: [&str; 8] = [
        "cd", "chdir", "pushd", "popd", "eval", "source", "z", "autojump",
    ];
    // What a command can follow without a separator.
    const BEFORE: [&str; 11] = [
        "if", "then", "elif", "else", "while", "until", "do", "!", "time", "command", "builtin",
    ];
    let word = |character: char| character.is_alphanumeric() || matches!(character, '_' | '-');
    // Going to the session's own folder leaves the shell where it was.
    let home = own
        .to_str()
        .filter(|own| own.starts_with('/'))
        .map(|own| format!("cd {own}"));
    let rest = match &home {
        Some(home) => command
            .split(home.as_str())
            .enumerate()
            .map(|(index, after)| {
                let ends = after.is_empty()
                    || after.starts_with(|next: char| next.is_whitespace() || ";&|".contains(next));
                if index == 0 || ends {
                    after.to_owned()
                } else {
                    format!("cd {after}")
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        None => command.to_owned(),
    }
    // A line that goes on after a backslash can break inside a word.
    .replace("\\\n", "");
    rest.split(|character: char| !word(character))
        .any(|word| MOVERS.contains(&word))
        || rest
            .split([';', '&', '|', '\n', '(', '{'])
            .filter_map(|part| {
                part.split_whitespace()
                    .find(|word| !BEFORE.contains(word) && !assigns(word))
            })
            .any(|command| {
                // A shell drops these from a word: `c''d` is `cd`.
                let command = command.replace(['"', '\'', '\\'], "");
                command == "."
                    || MOVERS.contains(&command.as_str())
                    || command.starts_with(['$', '`'])
            })
}

/// Whether a word sets a variable for the command after it: `A=1 make`.
fn assigns(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_may_change_the_folder_is_told_apart() {
        let own = Path::new("/work/shop");
        for moves in [
            "cd build",
            "cd build && make",
            "cd /work/shop/build && make",
            "cd /work/shopping",
            "make; cd ..",
            "cd /work/shop && cd build",
            "pushd /tmp",
            "eval \"$GO\"",
            ". ./env.sh",
            "make && source env.sh",
            "$GO build",
            "\"$GO\" build",
            "make && `next`",
            "chdir build",
            "if [ -f x ]; then . ./env.sh; fi",
            "for f in a b; do $GO; done",
            "A=1 . ./env.sh",
            "c''d /etc",
            "make; \"c\"d /etc",
            "c\\d /etc",
            "c\\\nd /etc",
        ] {
            assert!(may_move(moves, own), "{moves}");
        }
        for stays in [
            "cargo test",
            "git add .",
            "ls abcd",
            "cd /work/shop",
            "cd /work/shop && cargo test",
            "echo $HOME",
            "if [ -d x ]; then find . -name y; fi",
            "NAME=$HOME make",
            "grep \"a|b\" src",
            "\"./my tool\" run",
        ] {
            assert!(!may_move(stays, own), "{stays}");
        }
        // Without a folder of its own to compare, any move counts.
        assert!(may_move("cd /work/shop", Path::new("")));
    }

    #[test]
    fn a_command_says_where_it_runs_only_by_going_there_first() {
        assert!(says_where("cd /work/other && rm -rf build"));
        assert!(says_where("cd /work/other && make && make install | tail"));
        for unsaid in [
            "cd /work/other && make; rm -rf build",
            "cd /work/other && make || rm -rf build",
            "cd /work/other && make & rm -rf build",
            "cd /work/other && make\nrm -rf build",
            "rm -rf build",
            "cd build && rm -rf x",
            "cd /work/other; rm -rf build",
            "cd /work/$NAME && rm -rf build",
            "cd /work/other",
        ] {
            assert!(!says_where(unsaid), "{unsaid}");
        }
    }
}
