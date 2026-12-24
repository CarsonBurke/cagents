//! Where Claude's Bash runs a command.
//!
//! Claude Code keeps one shell folder between the main agent's Bash calls, so
//! a `cd` in one moves the next, and a permission request doesn't say where
//! its command would run. This follows the calls that may have moved it, to
//! say so of a command whose folder isn't known.

use super::*;

/// Said of a command that runs wherever earlier ones left the shell.
const MOVED: &str = "An earlier command may have changed the folder this runs in.";
/// Said of a subagent's command: one can work in a worktree of its own.
const SUBAGENT: &str = "A subagent can run this in a folder of its own.";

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
            return Some(SUBAGENT);
        }
        let own = string(request, "tool_use_id");
        let moved = self.again || self.first.as_deref().is_some_and(|first| first != own);
        moved.then_some(MOVED)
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
    const MOVERS: [&str; 7] = ["cd", "pushd", "popd", "eval", "source", "z", "autojump"];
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
    };
    rest.split(|character: char| !word(character))
        .any(|word| MOVERS.contains(&word))
        || rest
            .split([';', '&', '|', '\n', '(', '{'])
            .map(str::trim_start)
            .any(|part| {
                part.starts_with(". ")
                    || part
                        .trim_start_matches(['"', '\'', '\\'])
                        .starts_with(['$', '`'])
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
