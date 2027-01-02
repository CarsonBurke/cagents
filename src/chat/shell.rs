//! The simple commands in a line of shell, as far as reading one needs.
//!
//! An agent rarely runs `cagents send ID MESSAGE` bare. It wraps it: `2>&1 |
//! tail -1` after it, `cd repo &&` before it, the message in a heredoc, the
//! whole line inside `bash -lc '…'` when Codex runs it. Recognizing the
//! command means taking those apart the way a shell would, without running
//! anything: quoting is undone, redirections are set aside, and a heredoc's
//! body is attached to the command that reads it.
//!
//! Expansions are not performed. `$NAME`, `$(…)` and backticks stay in a word
//! as written, which is the honest rendering of an argument whose value the
//! transcript never saw. The one exception is `"$(cat <<'EOF' … EOF)"`, the
//! way agents pass a long message as one argument: its value is the heredoc,
//! which the line does show.

/// One command of a pipeline or list, with its words unquoted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Simple {
    /// The command and its arguments, after any `NAME=value` prefixes.
    pub argv: Vec<String>,
    /// What the command reads on standard input, where the line says.
    pub stdin: Stdin,
    /// Whether it runs only if the command before it failed, as after `||`,
    /// so the line does not say that it ran.
    pub guarded: bool,
    /// Whether it sends output into a file, which no other field records:
    /// a redirection that writes, past `/dev/null` and a descriptor, its own
    /// or that of a bare redirection beside it, as in `> f; cat a`.
    pub writes: bool,
    /// Whether something besides its words runs another program: a
    /// substitution in a `NAME=value` prefix, a redirection's target or a
    /// heredoc, or a prefix naming a program the command will start, such
    /// as `LESSOPEN` or `PAGER`; or a bare assignment beside it that
    /// substitutes, as in `X=$(make); cat a`.
    pub runs_hidden: bool,
    /// How a command with visible output can hand off to the next command.
    pub output_link: OutputLink,
    /// Whether its standard output goes elsewhere than the line's: into a
    /// file, `/dev/null` or another descriptor.
    pub hides_output: bool,
    /// The files its redirections write, as the line names them.
    pub targets: Vec<String>,
    /// Whether it runs in the background, as before `&`, alongside what
    /// follows it.
    pub background: bool,
    /// Whether what follows it runs only if it succeeded, as after `&&`,
    /// wherever its output goes.
    pub required: bool,
    /// Whether it is in a subshell, `(…)`, whose operators the line keeps no
    /// record of.
    pub grouped: bool,
    /// How many subshells start with it, and how many end with it: what a
    /// `cd` in one changes ends with it.
    pub opens: usize,
    pub closes: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutputLink {
    #[default]
    None,
    Pipe,
    And,
}

/// Whether `word` holds a substitution, which runs a command the line names
/// only as text: `$(…)`, backticks, `<(…)` or `>(…)`.
pub fn substitutes(word: &str) -> bool {
    word.contains("$(") || word.contains('`') || word.contains("<(") || word.contains(">(")
}

/// The variables a command reads as a program to start.
const PROGRAM_VARIABLES: &[&str] = &[
    "LESSOPEN",
    "LESSCLOSE",
    "PAGER",
    "GIT_PAGER",
    "BAT_PAGER",
    "MANPAGER",
    "EDITOR",
    "VISUAL",
    "GIT_EXTERNAL_DIFF",
    "BASH_ENV",
    "ENV",
    "LD_PRELOAD",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Stdin {
    /// Inherited, or from somewhere the line does not show.
    #[default]
    Unknown,
    /// A heredoc's or a herestring's text.
    Text(String),
    /// The file a `<` redirection names.
    File(String),
    /// The command before it in a pipeline.
    Pipe,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    /// `|`, `||`, `&&`, `;`, `&`, a newline, or a parenthesis: anything that
    /// ends a simple command.
    Separator(&'static str),
    /// A redirection operator; the word after it is its target.
    Redirect {
        operator: &'static str,
        input: bool,
        stdout: bool,
    },
    /// A descriptor duplication or close, such as `2>&1` or `1>&-`.
    Descriptor {
        stdout: bool,
        input: bool,
    },
}

/// The simple commands in `line`, in order, unwrapping `sh -c SCRIPT` and its
/// relatives into the commands of their script. `None` when the line does not
/// lex, as an unterminated quote is a command no shell ran as written, or
/// when it holds a compound command: a loop's or a conditional's body runs
/// any number of times, which its words alone do not tell.
pub(crate) fn commands(line: &str) -> Option<Vec<Simple>> {
    commands_at(line, 0)
}

/// The commands that change a shell's folder, or can.
pub const MOVERS: [&str; 8] = [
    "cd", "chdir", "pushd", "popd", "eval", "source", "z", "autojump",
];

/// Where a line's commands act, going by the folder it starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// In that folder.
    Start,
    /// All of it in this one, which it goes to first.
    Folder(String),
    /// In that folder, and with `git -C` in this one.
    Also(String),
    /// In that folder or another one: it goes elsewhere in some way that isn't
    /// a single full path, or can't be read.
    Unknown,
}

/// Where `line` acts. A script or a program it runs can still go anywhere.
pub fn place(line: &str) -> Place {
    place_at(line, 0)
}

fn place_at(line: &str, depth: usize) -> Place {
    // What tells Git where to work besides its options and the folder.
    const GIT_PLACES: [&str; 6] = [
        "git_dir",
        "git_work_tree",
        "git_common_dir",
        "git_index_file",
        "git_config",
        "core.worktree",
    ];
    fn base(word: &str) -> &str {
        word.rsplit('/').next().unwrap_or(word)
    }
    // A full path that means itself, in quotes or not.
    let plain = |path: &str| {
        path.starts_with('/')
            && !path.contains(|c: char| c.is_control() || "$`*?[]{}~\\<>()".contains(c))
            && path.split('/').all(|part| part != "..")
    };
    // One way of several a shell would write out, as in `{cd,/main}`. A word
    // with a space or a quote in it was quoted, as JSON is.
    let expands = |word: &str| {
        word.starts_with('{')
            && (word.contains(',') || word.contains(".."))
            && !word.contains(|c: char| c.is_whitespace() || "\"'".contains(c))
    };
    let lower = line.to_ascii_lowercase();
    if GIT_PLACES.iter().any(|name| lower.contains(name)) {
        return Place::Unknown;
    }
    let Some((outer, _)) = simple_commands(line, depth) else {
        return Place::Unknown;
    };
    if let [whole] = outer.as_slice()
        && depth < MAX_NESTING
        && let Some(script) = script(&whole.argv)
    {
        // What the script reads can be a script of its own, as in `sh -c sh`.
        let reads = match &whole.stdin {
            Stdin::Unknown => false,
            Stdin::File(path) => path != "/dev/null",
            Stdin::Text(_) | Stdin::Pipe => true,
        };
        return if whole.runs_hidden || reads {
            Place::Unknown
        } else {
            place_at(script, depth + 1)
        };
    }
    // Of the line's own shell: a `cd` in the script of one it starts ends with
    // that script, and `commands` doesn't show where that is.
    let first = outer.first().map(|simple| simple.argv.clone());
    let Some(simples) = unwrap_scripts(outer, depth, false) else {
        return Place::Unknown;
    };
    let goes = match first.as_deref() {
        Some([cd, folder]) if cd == "cd" && plain(folder) => Some(folder),
        _ => None,
    };
    let mut paths: Vec<&str> = Vec::new();
    for simple in &simples[usize::from(goes.is_some())..] {
        let argv = &simple.argv;
        let has = |name: &str| argv.iter().any(|word| base(word) == name);
        let shell = ["sh", "bash", "zsh", "dash", "ksh", "fish"]
            .iter()
            .any(|name| has(name));
        // A script given as text, which `commands` didn't take apart.
        let script = shell
            && (simple.stdin != Stdin::Unknown
                || argv.iter().any(|word| {
                    word.strip_prefix('-')
                        .is_some_and(|flags| !flags.starts_with('-') && flags.contains('c'))
                }));
        let git = has("git") || has("env");
        // Any other command can be one that runs its words, as `command` does.
        let words_only = argv
            .first()
            .is_some_and(|name| ["echo", "printf", "test", "[", "exit"].contains(&name.as_str()));
        let hides_words = argv.first().is_some_and(|name| name.contains(['$', '{']))
            || !words_only
                && argv
                    .iter()
                    .any(|word| word.starts_with('$') || expands(word));
        // An alias of Git's can run a whole line.
        let alias = |word: &String| {
            let word = word.to_ascii_lowercase();
            word.starts_with("alias.") || word.starts_with("--config-env")
        };
        if script
            || simple.runs_hidden
            || argv.iter().any(|word| substitutes(word))
            || argv.iter().any(|word| MOVERS.contains(&word.as_str()))
            || hides_words
            || argv.first().is_some_and(|name| name == ".")
            || matches!(argv.as_slice(), [by, dot, ..] if dot == "." && ["command", "builtin"].contains(&by.as_str()))
            || git && argv.iter().any(|word| word.contains('$') || alias(word))
        {
            return Place::Unknown;
        }
        let mut words = argv.iter().map(String::as_str);
        while let Some(word) = words.next().filter(|_| git) {
            let path = match word.strip_prefix("-C") {
                Some("") => words.next().unwrap_or_default(),
                Some(path) => path,
                None if ["--git-dir", "--work-tree", "--chdir"]
                    .iter()
                    .any(|option| word.starts_with(option)) =>
                {
                    return Place::Unknown;
                }
                None => continue,
            };
            if !plain(path) {
                return Place::Unknown;
            }
            paths.push(path);
        }
    }
    let Some(folder) = goes else {
        return match paths.split_first() {
            None => Place::Start,
            Some((path, rest)) if rest.iter().all(|other| other == path) => {
                Place::Also((*path).to_owned())
            }
            Some(_) => Place::Unknown,
        };
    };
    // Only what follows after `&&`, or in a pipe with such, runs there for
    // certain: the rest would run also if going there failed.
    let gated = simples.len() == 1
        || simples[0].required
            && simples
                .windows(2)
                .all(|pair| pair[0].required || pair[1].stdin == Stdin::Pipe);
    let loose = simples
        .iter()
        .any(|simple| simple.guarded || simple.background || simple.grouped);
    if gated && !loose && paths.iter().all(|path| path == folder) {
        Place::Folder(folder.clone())
    } else {
        Place::Unknown
    }
}

/// The words that open or continue a compound command where a command name
/// would be.
const RESERVED: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "select", "function", "{", "}",
];

/// How deep `sh -c` wrapping and `$(cat <<EOF …)` are followed. Real lines
/// nest once or twice.
const MAX_NESTING: usize = 4;

/// The simple commands in `line`, as [`commands`] reads them, with a `for`
/// loop over words the line spells out unrolled into one pass per word: the
/// loop runs its body once for each, which its words alone do tell.
///
/// In each pass `$NAME` and `${NAME}` in the body's words read as that
/// pass's word, though a shell would not expand them inside single quotes,
/// which the unquoted words no longer show; a heredoc's text is left as
/// written. A loop over anything the line does not spell out, such as
/// `$@`, a glob or a substitution, or one nested in another, is still a
/// compound command, and so is a loop whose output is piped or redirected
/// as a whole.
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub(crate) fn unrolled_commands(line: &str) -> Option<Vec<Simple>> {
    unrolled_at(line, 0)
}

fn unrolled_at(line: &str, depth: usize) -> Option<Vec<Simple>> {
    let (simples, _) = list(line, depth)?;
    unwrap_scripts(unroll(simples, line, false)?, depth, true)
}

/// What [`simple_commands`] leaves unread because of its loops, each unrolled
/// as [`unrolled_commands`] does, also where what reads its output is piped
/// after it. A word with a space in it is not read: unquoted, a shell splits
/// it, and the words don't show whether it was.
pub fn loop_passes(line: &str, depth: usize) -> Option<Vec<Simple>> {
    let (simples, _) = list(line, depth)?;
    let splits = simples.iter().any(|simple| {
        simple.argv[0] == "for"
            && simple
                .argv
                .iter()
                .any(|word| word.contains(char::is_whitespace))
    });
    if splits {
        return None;
    }
    unroll(simples, line, true)
}

fn commands_at(line: &str, depth: usize) -> Option<Vec<Simple>> {
    let (simples, _) = simple_commands(line, depth)?;
    unwrap_scripts(simples, depth, false)
}

/// `simples` with each `sh -c SCRIPT` replaced by the commands of its
/// script, its loops `unrolling` as [`unrolled_commands`] does.
fn unwrap_scripts(simples: Vec<Simple>, depth: usize, unrolling: bool) -> Option<Vec<Simple>> {
    if depth >= MAX_NESTING {
        return Some(simples);
    }
    let mut unwrapped = Vec::with_capacity(simples.len());
    for simple in simples {
        match script(&simple.argv) {
            Some(script) => {
                let mut inner = if unrolling {
                    unrolled_at(script, depth + 1)?
                } else {
                    commands_at(script, depth + 1)?
                };
                // What the wrapper's own redirections, pipe and guard did
                // applies to its script: `bash -c 'cat a' > b` writes `b`,
                // and nothing after `make || bash -c '…'` surely ran.
                for command in &mut inner {
                    command.writes |= simple.writes;
                    command.guarded |= simple.guarded;
                    command.runs_hidden |= simple.runs_hidden;
                }
                if let Some(first) = inner.first_mut()
                    && first.stdin == Stdin::Unknown
                {
                    first.stdin = simple.stdin.clone();
                }
                unwrapped.extend(inner);
            }
            None => unwrapped.push(simple),
        }
    }
    Some(unwrapped)
}

/// A shell list before expanding its shell wrappers. The optional index is
/// the command whose status and visible output can describe the whole list.
pub fn simple_commands(line: &str, depth: usize) -> Option<(Vec<Simple>, Option<usize>)> {
    let (simples, result) = list(line, depth)?;
    if simples.iter().any(is_reserved) {
        return None;
    }
    Some((simples, result))
}

/// Whether `simple` opens or continues a compound command.
fn is_reserved(simple: &Simple) -> bool {
    RESERVED.contains(&simple.argv[0].as_str())
}

/// The simple commands of `line`, compound commands' words among them.
fn list(line: &str, depth: usize) -> Option<(Vec<Simple>, Option<usize>)> {
    let (tokens, heredocs) = lex(line, depth)?;
    let mut heredocs = heredocs.into_iter();
    let mut simples = Vec::new();
    let mut current = Simple::default();
    let mut assignments = true;
    let mut tokens = tokens
        .into_iter()
        .chain(std::iter::once(Token::Separator(";")));
    let mut result = None;
    let mut has_command = false;
    let mut redirects_stdout = false;
    let mut groups = Vec::new();
    // The subshells opened since the last command.
    let mut opening = 0;
    // A redirection with no command, as `> out.txt`, still truncates or
    // creates its file, and `X=$(make)` alone still runs `make`. Neither is
    // a command of its own, so what it did is told on the command after it,
    // or on the one before where it ends the line.
    let mut bare = (false, false);
    let mut finish = |current: &mut Simple, simples: &mut Vec<Simple>| {
        let mut simple = std::mem::take(current);
        if simple.argv.is_empty() {
            bare.0 |= simple.writes;
            bare.1 |= simple.runs_hidden;
        } else {
            simple.writes |= std::mem::take(&mut bare.0);
            simple.runs_hidden |= std::mem::take(&mut bare.1);
            simples.push(simple);
        }
    };
    while let Some(token) = tokens.next() {
        match token {
            Token::Word(word) => {
                has_command = true;
                if assignments && is_assignment(&word) {
                    let name = word.split_once('=').map_or("", |(name, _)| name);
                    if substitutes(&word) || PROGRAM_VARIABLES.contains(&name) {
                        current.runs_hidden = true;
                    }
                    continue;
                }
                assignments = false;
                current.argv.push(word);
            }
            Token::Descriptor { stdout, input } => {
                has_command = true;
                redirects_stdout |= stdout;
                if input {
                    current.stdin = Stdin::Unknown;
                }
            }
            Token::Redirect {
                operator,
                input,
                stdout,
            } => {
                has_command = true;
                redirects_stdout |= stdout;
                let target = match tokens.next() {
                    Some(Token::Word(word)) => word,
                    _ => return None,
                };
                if substitutes(&target) {
                    current.runs_hidden = true;
                }
                match operator {
                    "<<" | "<<-" => {
                        // `lex` gives every heredoc operator a body.
                        let body = heredocs.next().unwrap_or_default();
                        // Whether the delimiter was quoted, which keeps the
                        // body literal, is not kept; a substitution in it is
                        // taken to run.
                        if substitutes(&body) {
                            current.runs_hidden = true;
                        }
                        if input {
                            current.stdin = Stdin::Text(body);
                        }
                    }
                    "<<<" if input => current.stdin = Stdin::Text(format!("{target}\n")),
                    "<" if input => current.stdin = Stdin::File(target),
                    _ => {
                        if input {
                            current.stdin = Stdin::Unknown;
                        }
                        if matches!(operator, ">" | ">>" | ">|" | "<>" | ">&")
                            && target != "/dev/null"
                        {
                            current.writes = true;
                            current.targets.push(target);
                        }
                    }
                }
            }
            // A pipeline or conditional may continue on the next line.
            Token::Separator("\n")
                if !has_command && (current.stdin == Stdin::Pipe || current.guarded) => {}
            Token::Separator(separator) => {
                let guarded = current.guarded || groups.last().copied().unwrap_or(false);
                if has_command {
                    let reports = !current.argv.is_empty() && !guarded && !redirects_stdout;
                    result =
                        (reports && matches!(separator, ";" | "\n" | ")")).then_some(simples.len());
                    if reports {
                        current.output_link = match separator {
                            "|" => OutputLink::Pipe,
                            "&&" => OutputLink::And,
                            _ => OutputLink::None,
                        };
                    }
                } else if matches!(separator, "|" | "||" | "&&" | "&") {
                    // An operator after a subshell applies to the entire group.
                    result = None;
                }
                current.hides_output = redirects_stdout;
                current.background = separator == "&";
                current.required = separator == "&&";
                current.grouped = !groups.is_empty();
                if !current.argv.is_empty() {
                    current.opens = std::mem::take(&mut opening);
                }
                finish(&mut current, &mut simples);
                assignments = true;
                has_command = false;
                redirects_stdout = false;
                match separator {
                    "|" => current.stdin = Stdin::Pipe,
                    "||" => current.guarded = true,
                    "(" => {
                        groups.push(guarded);
                        opening += 1;
                        result = None;
                    }
                    ")" => {
                        if groups.pop().is_none() {
                            result = None;
                        }
                        if opening > 0 {
                            opening -= 1;
                        } else if let Some(last) = simples.last_mut() {
                            last.closes += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(last) = simples.last_mut() {
        last.writes |= bare.0;
        last.runs_hidden |= bare.1;
    }
    if !groups.is_empty() || simples.iter().any(|simple| simple.argv[0] == "!") {
        result = None;
    }
    Some((simples, result))
}

/// The most commands unrolling loops may leave a line, past which it is
/// read as written: a card of so many steps is no easier to read than the
/// command, and each would be prepared and drawn.
const MAX_UNROLLED: usize = 48;

/// `simples` with each `for NAME in WORD…; do BODY; done` replaced by its
/// body once for each word, `NAME` read as that word. `None` while any
/// other compound command remains, or where `line`, which `simples` were
/// read from, quotes `NAME` so that a shell would not read it: in single
/// quotes, or in a heredoc or here-string, whose quoting the words no
/// longer keep. Nor is a loop read that gives `NAME` another value, or,
/// unless `piped`, one whose output is piped.
fn unroll(simples: Vec<Simple>, line: &str, piped: bool) -> Option<Vec<Simple>> {
    let Some(start) = simples.iter().position(|simple| simple.argv[0] == "for") else {
        return (!simples.iter().any(is_reserved)).then_some(simples);
    };
    let head = &simples[start];
    let [_, name, keyword, words @ ..] = head.argv.as_slice() else {
        return None;
    };
    // Words the line spells out: anything a shell would expand first, as
    // `$@`, a glob, a brace or a substitution, holds what it never showed.
    let literal = |word: &String| !word.contains(['$', '`', '*', '?', '[', '{', '~']);
    if keyword != "in"
        || !is_assignment(&format!("{name}="))
        || words.is_empty()
        || !words.iter().all(literal)
        || head.guarded
        || head.writes
        || head.runs_hidden
        || head.stdin != Stdin::Unknown
    {
        return None;
    }
    // The body runs from `do` to the first `done`; one nested loop's
    // `done` would end it early, so any compound word in it is refused.
    let opened = simples.get(start + 1)?;
    if opened.argv[0] != "do" {
        return None;
    }
    let end = start
        + 1
        + simples[start + 1..]
            .iter()
            .position(|simple| simple.argv[0] == "done")?;
    let mut body = Vec::with_capacity(end - start - 1);
    let mut first = opened.clone();
    first.argv.remove(0);
    if !first.argv.is_empty() {
        // After `do`, assignments were read as its words.
        first.runs_hidden |= first
            .argv
            .iter()
            .take_while(|word| is_assignment(word))
            .any(|word| substitutes(word));
        body.push(first);
    }
    body.extend(simples[start + 2..end].iter().cloned());
    let closed = &simples[end];
    // A loop whose output as a whole is piped or redirected is more than
    // its passes.
    if body.is_empty()
        || body.iter().any(is_reserved)
        || closed.argv.len() != 1
        || closed.writes
        || closed.stdin != Stdin::Unknown
        || (!piped
            && simples
                .get(end + 1)
                .is_some_and(|after| after.stdin == Stdin::Pipe))
    {
        return None;
    }
    let names = |text: &str| substitute(text, name, "\0") != text;
    if body
        .iter()
        .any(|simple| matches!(&simple.stdin, Stdin::Text(text) if names(text)))
        || single_quoted(line).any(names)
        || assigns(line, name)
    {
        return None;
    }
    let length = simples.len() - (end + 1 - start) + words.len() * body.len();
    if length > MAX_UNROLLED {
        return None;
    }
    let mut unrolled = Vec::with_capacity(length);
    unrolled.extend(simples[..start].iter().cloned());
    let first = unrolled.len();
    for word in words {
        unrolled.extend(body.iter().map(|simple| {
            let mut pass = simple.clone();
            for argument in &mut pass.argv {
                *argument = substitute(argument, name, word);
            }
            if let Stdin::File(path) = &mut pass.stdin {
                *path = substitute(path, name, word);
            }
            pass
        }));
    }
    unrolled[first].opens += head.opens;
    if let Some(last) = unrolled.last_mut() {
        // What ends the loop follows its last pass.
        last.runs_hidden |= closed.runs_hidden;
        last.background |= closed.background;
        last.required = closed.required;
        last.closes += closed.closes;
    }
    unrolled.extend(simples[end + 1..].iter().cloned());
    // A later loop is unrolled the same way.
    unroll(unrolled, line, piped)
}

/// Whether `line` gives the variable `name` a value of its own.
fn assigns(line: &str, name: &str) -> bool {
    line.match_indices(&format!("{name}=")).any(|(at, _)| {
        line[..at]
            .chars()
            .next_back()
            .is_none_or(|before| before.is_whitespace() || ";&|(".contains(before))
    })
}

/// The text of each single-quoted span of `line`, outside double quotes
/// and escapes.
fn single_quoted(line: &str) -> impl Iterator<Item = &str> {
    let mut spans = Vec::new();
    let (mut double, mut escaped, mut opened) = (false, false, None);
    for (at, char) in line.char_indices() {
        if let Some(start) = opened {
            if char == '\'' {
                spans.push(&line[start..at]);
                opened = None;
            }
            continue;
        }
        match char {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => double = !double,
            '\'' if !double => opened = Some(at + 1),
            _ => {}
        }
    }
    spans.into_iter()
}

/// `word` with `$name` and `${name}` read as `value`.
fn substitute(word: &str, name: &str, value: &str) -> String {
    let braced = format!("${{{name}}}");
    let mut read = String::with_capacity(word.len());
    let mut rest = word;
    while let Some(at) = rest.find('$') {
        read.push_str(&rest[..at]);
        let from = &rest[at..];
        if let Some(after) = from.strip_prefix(braced.as_str()) {
            read.push_str(value);
            rest = after;
        } else if let Some(after) = from[1..].strip_prefix(name)
            && !after.starts_with(|next: char| next == '_' || next.is_ascii_alphanumeric())
        {
            read.push_str(value);
            rest = after;
        } else {
            read.push('$');
            rest = &from[1..];
        }
    }
    read.push_str(rest);
    read
}

/// The script of `sh -c SCRIPT`, `bash -lc SCRIPT` and the like.
pub fn script(argv: &[String]) -> Option<&str> {
    let (program, arguments) = argv.split_first()?;
    if !matches!(
        program.rsplit('/').next(),
        Some("sh" | "bash" | "zsh" | "dash" | "ksh")
    ) {
        return None;
    }
    let mut arguments = arguments.iter();
    while let Some(argument) = arguments.next() {
        if matches!(
            argument.as_str(),
            "--noprofile" | "--norc" | "--posix" | "--login"
        ) {
            continue;
        }
        let flags = argument.strip_prefix('-')?;
        if flags.starts_with('-') || flags.is_empty() {
            return None;
        }
        if flags.contains('c') {
            return arguments.next().map(String::as_str);
        }
        // `-o option` takes a value.
        if flags.ends_with('o') {
            arguments.next();
        }
    }
    None
}

/// What `script` prints when it is only `cat` reading a heredoc, less the
/// trailing newlines a command substitution drops.
fn heredoc_output(script: &str, depth: usize) -> Option<String> {
    match commands_at(script, depth)?.as_slice() {
        [
            Simple {
                argv,
                stdin: Stdin::Text(body),
                ..
            },
        ] if argv == &["cat"] => Some(body.trim_end_matches('\n').to_owned()),
        _ => None,
    }
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

/// One command a line opens with, as [`openings`] reads it.
#[derive(Debug, Default)]
pub(super) struct Opening {
    /// The command and its arguments, after any `NAME=value` prefixes.
    pub(super) words: Vec<String>,
    /// Whether it sets variables, for its command or by itself.
    pub(super) assigns: bool,
    /// Whether a word of it runs a command of its own; see [`substitutes`].
    pub(super) substitutes: bool,
    /// Whether a prefix variable names a program to start, as `LD_PRELOAD`
    /// or `LESSOPEN` does.
    pub(super) runs_hidden: bool,
    /// Whether a redirection writes to a file besides `/dev/null`.
    pub(super) writes: bool,
    /// The byte its command starts at, past its `NAME=value` prefixes.
    /// `None` where there is none, as in a blank line or a comment.
    pub(super) starts: Option<usize>,
    /// What ends it, as `&&` or a newline; empty where the line ends.
    pub(super) ends: &'static str,
    /// The byte after what ends it.
    pub(super) next: usize,
}

/// The commands `line` opens with, one at a time and only as far as they are
/// asked for. What doesn't lex is a last one that starts and has no words.
pub(super) fn openings(line: &str) -> impl Iterator<Item = Opening> {
    let mut lexer = Lexer::new(line, 0);
    let mut from = 0;
    std::iter::from_fn(move || {
        if lexer.at >= lexer.chars.len() {
            return None;
        }
        let first = lexer.at;
        let mut opening = Opening::default();
        let mut starts = None;
        while let Some(character) = lexer.peek(0) {
            let at = lexer.at;
            lexer.tokens.clear();
            if lexer.step(character).is_none() {
                opening = Opening::default();
                starts = Some(first);
                lexer.at = lexer.chars.len();
                break;
            }
            match lexer.tokens.first() {
                Some(Token::Separator(separator)) => {
                    opening.ends = separator;
                    break;
                }
                Some(Token::Word(word)) => {
                    opening.substitutes |= substitutes(word);
                    if opening.words.is_empty() && is_assignment(word) {
                        opening.assigns = true;
                        let name = word.split_once('=').map_or("", |(name, _)| name);
                        opening.runs_hidden |= PROGRAM_VARIABLES.contains(&name);
                    } else {
                        starts.get_or_insert(at);
                        opening.words.push(word.clone());
                    }
                }
                Some(&Token::Redirect { operator, .. }) => {
                    starts.get_or_insert(at);
                    if let Some(Token::Word(target)) = lexer.tokens.get(1) {
                        opening.substitutes |= substitutes(target);
                        if matches!(operator, ">" | ">>" | ">|" | "<>" | ">&")
                            && target.as_str() != "/dev/null"
                        {
                            opening.writes = true;
                        }
                    }
                }
                Some(Token::Descriptor { .. }) => {
                    starts.get_or_insert(at);
                }
                None => {}
            }
        }
        let bytes = |from: usize, to: usize| -> usize {
            lexer.chars[from..to].iter().map(|ch| ch.len_utf8()).sum()
        };
        opening.starts = starts.map(|at| from + bytes(first, at));
        from += bytes(first, lexer.at);
        opening.next = from;
        Some(opening)
    })
}

/// The tokens of `line`, and the bodies of its heredocs in the order their
/// operators appear.
fn lex(line: &str, depth: usize) -> Option<(Vec<Token>, Vec<String>)> {
    let mut lexer = Lexer::new(line, depth);
    lexer.run()?;
    // A heredoc whose body the line never reached still has an operator.
    let missing = lexer.pending.len();
    lexer
        .heredocs
        .extend(std::iter::repeat_n(String::new(), missing));
    Some((lexer.tokens, lexer.heredocs))
}

struct Lexer {
    /// How deeply the line being lexed is nested in others.
    depth: usize,
    chars: Vec<char>,
    at: usize,
    tokens: Vec<Token>,
    heredocs: Vec<String>,
    /// Heredocs whose operator has been read and whose body starts on the
    /// next line: their delimiter, and whether leading tabs are stripped.
    pending: Vec<Heredoc>,
}

struct Heredoc {
    delimiter: String,
    strip_tabs: bool,
    quoted: bool,
}

impl Lexer {
    fn new(line: &str, depth: usize) -> Self {
        Self {
            depth,
            chars: line.chars().collect(),
            at: 0,
            tokens: Vec::new(),
            heredocs: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn peek(&self, offset: usize) -> Option<char> {
        self.chars.get(self.at + offset).copied()
    }

    fn run(&mut self) -> Option<()> {
        while let Some(character) = self.peek(0) {
            self.step(character)?;
        }
        Some(())
    }

    /// Reads what starts at `character`, the next one: a token, a comment or
    /// a space.
    fn step(&mut self, character: char) -> Option<()> {
        match character {
            ' ' | '\t' => self.at += 1,
            '\\' if self.peek(1) == Some('\n') => self.at += 2,
            '\n' => {
                self.at += 1;
                self.tokens.push(Token::Separator("\n"));
                self.bodies();
            }
            '#' => {
                while self.peek(0).is_some_and(|character| character != '\n') {
                    self.at += 1;
                }
            }
            '|' | '&' | ';' | '(' | ')' => self.separator()?,
            // `<(…)` and `>(…)` are process substitutions: words.
            '<' | '>' if self.peek(1) == Some('(') => self.word()?,
            '<' | '>' => self.redirect(None)?,
            _ => self.word()?,
        }
        Some(())
    }

    fn separator(&mut self) -> Option<()> {
        let pair = (self.peek(0), self.peek(1));
        let (token, width) = match pair {
            (Some('|'), Some('|')) => ("||", 2),
            (Some('&'), Some('&')) => ("&&", 2),
            (Some(';'), Some(';')) => (";;", 2),
            // `|&` pipes standard error too, and `&>` redirects both.
            (Some('|'), Some('&')) => ("|", 2),
            (Some('&'), Some('>')) => {
                self.at += 1;
                return self.redirect(Some((false, true)));
            }
            (Some('|'), _) => ("|", 1),
            (Some('&'), _) => ("&", 1),
            (Some(';'), _) => (";", 1),
            (Some('('), _) => ("(", 1),
            _ => (")", 1),
        };
        self.at += width;
        self.tokens.push(Token::Separator(token));
        Some(())
    }

    /// A redirection starting at `<` or `>`, past any descriptor before it.
    fn redirect(&mut self, descriptor: Option<(bool, bool)>) -> Option<()> {
        let rest: String = self.chars[self.at..].iter().take(3).collect();
        let operator = ["<<<", "<<-", "<<", "<&", "<>", "<", ">>", ">&", ">|", ">"]
            .into_iter()
            .find(|operator| rest.starts_with(operator))?;
        let (input, stdout) =
            descriptor.unwrap_or_else(|| (operator.starts_with('<'), operator.starts_with('>')));
        self.at += operator.chars().count();
        while matches!(self.peek(0), Some(' ' | '\t')) {
            self.at += 1;
        }
        // `2>&1`, `>&-`: a descriptor, not a word to read. `>& file`
        // redirects both streams to a file, which is.
        if operator.ends_with('&') {
            let ends = |character: Option<char>| {
                character.is_none_or(|character| " \t\n;|&)".contains(character))
            };
            let start = self.at;
            while self
                .peek(0)
                .is_some_and(|character| character.is_ascii_digit() || character == '-')
            {
                self.at += 1;
            }
            if self.at > start && ends(self.peek(0)) {
                self.tokens.push(Token::Descriptor { stdout, input });
                return Some(());
            }
            self.at = start;
            if ends(self.peek(0)) {
                return Some(());
            }
        }
        let target = if matches!(operator, "<<" | "<<-") {
            let heredoc = self.heredoc(operator == "<<-")?;
            let target = heredoc.delimiter.clone();
            self.pending.push(heredoc);
            target
        } else {
            self.read_word()?
        };
        self.tokens.push(Token::Redirect {
            operator,
            input,
            stdout,
        });
        self.tokens.push(Token::Word(target));
        Some(())
    }

    fn heredoc(&mut self, strip_tabs: bool) -> Option<Heredoc> {
        let start = self.at;
        let delimiter = self.read_word()?;
        let spelling = &self.chars[start..self.at];
        let quoted = spelling.iter().any(|&ch| matches!(ch, '\'' | '"'))
            || spelling
                .windows(2)
                .any(|pair| pair[0] == '\\' && pair[1] != '\n');
        Some(Heredoc {
            delimiter,
            strip_tabs,
            quoted,
        })
    }

    /// Reads the bodies of the heredocs opened on the line just ended.
    fn bodies(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        let bodies = self.read_bodies(pending);
        self.heredocs.extend(bodies);
    }

    /// Reads the bodies of `pending` heredocs, in order, from the start of a
    /// line.
    fn read_bodies(&mut self, pending: Vec<Heredoc>) -> Vec<String> {
        let mut bodies = Vec::with_capacity(pending.len());
        for Heredoc {
            delimiter,
            strip_tabs,
            quoted,
        } in pending
        {
            let mut body = String::new();
            let mut line = String::new();
            while self.at < self.chars.len() {
                let end = self.chars[self.at..]
                    .iter()
                    .position(|character| *character == '\n')
                    .map_or(self.chars.len(), |offset| self.at + offset);
                let mut physical = &self.chars[self.at..end];
                self.at = (end + 1).min(self.chars.len());
                if strip_tabs && line.is_empty() {
                    let tabs = physical.iter().take_while(|&&ch| ch == '\t').count();
                    physical = &physical[tabs..];
                }
                line.extend(physical);
                // An unquoted heredoc joins escaped newlines before matching
                // the delimiter. Tabs after a joined newline are interior.
                let continued = !quoted
                    && end < self.chars.len()
                    && physical.iter().rev().take_while(|&&ch| ch == '\\').count() % 2 == 1;
                if continued {
                    line.pop();
                    continue;
                }
                if line == delimiter {
                    break;
                }
                body.push_str(&line);
                body.push('\n');
                line.clear();
            }
            bodies.push(body);
        }
        bodies
    }

    fn word(&mut self) -> Option<()> {
        // A descriptor written before a redirection, as in `2>&1`.
        let digits = self.chars[self.at..]
            .iter()
            .take_while(|character| character.is_ascii_digit())
            .count();
        if digits > 0 && matches!(self.peek(digits), Some('<' | '>')) {
            let descriptor = &self.chars[self.at..self.at + digits];
            let (last, leading) = descriptor.split_last()?;
            let low = leading.iter().all(|&ch| ch == '0');
            self.at += digits;
            return self.redirect(Some((low && *last == '0', low && *last == '1')));
        }
        let word = self.read_word()?;
        self.tokens.push(Token::Word(word));
        Some(())
    }

    /// One word, its quoting removed. Stops at whitespace or an operator.
    fn read_word(&mut self) -> Option<String> {
        let mut word = String::new();
        while let Some(character) = self.peek(0) {
            match character {
                '<' | '>' if self.peek(1) == Some('(') => self.substitution(&mut word)?,
                ' ' | '\t' | '\n' | '|' | '&' | ';' | '<' | '>' | '(' | ')' => break,
                '\\' => {
                    match self.peek(1) {
                        Some('\n') => {}
                        Some(escaped) => word.push(escaped),
                        None => {
                            word.push('\\');
                            self.at += 1;
                            break;
                        }
                    }
                    self.at += 2;
                }
                '\'' => {
                    self.at += 1;
                    loop {
                        match self.peek(0)? {
                            '\'' => break,
                            character => word.push(character),
                        }
                        self.at += 1;
                    }
                    self.at += 1;
                }
                '"' => {
                    self.at += 1;
                    self.double_quoted(&mut word)?;
                }
                '$' if self.peek(1) == Some('\'') => {
                    self.at += 2;
                    self.ansi_quoted(&mut word)?;
                }
                '$' if self.peek(1) == Some('(') => self.substitution(&mut word)?,
                '`' => self.backticks(&mut word)?,
                character => {
                    word.push(character);
                    self.at += 1;
                }
            }
        }
        Some(word)
    }

    /// The inside of `"…"`, from after its opening quote to after its close.
    fn double_quoted(&mut self, word: &mut String) -> Option<()> {
        loop {
            match self.peek(0)? {
                '"' => {
                    self.at += 1;
                    return Some(());
                }
                '\\' => {
                    match self.peek(1)? {
                        '\n' => {}
                        escaped @ ('$' | '`' | '"' | '\\') => word.push(escaped),
                        other => {
                            word.push('\\');
                            word.push(other);
                        }
                    }
                    self.at += 2;
                }
                '$' if self.peek(1) == Some('(') => self.substitution(word)?,
                '`' => self.backticks(word)?,
                character => {
                    word.push(character);
                    self.at += 1;
                }
            }
        }
    }

    /// The inside of `$'…'`, with its C escapes resolved.
    fn ansi_quoted(&mut self, word: &mut String) -> Option<()> {
        loop {
            match self.peek(0)? {
                '\'' => {
                    self.at += 1;
                    return Some(());
                }
                '\\' => {
                    let escaped = self.peek(1)?;
                    // A character by its code: how long that can be, and
                    // what it counts in.
                    let code = match escaped {
                        'x' => Some((2, 2, 16)),
                        'u' => Some((2, 4, 16)),
                        'U' => Some((2, 8, 16)),
                        '0'..='7' => Some((1, 3, 8)),
                        _ => None,
                    };
                    if let Some((from, most, radix)) = code {
                        let digits: String = (from..from + most)
                            .map_while(|offset| self.peek(offset))
                            .take_while(|digit| digit.is_digit(radix))
                            .collect();
                        if let Ok(code) = u32::from_str_radix(&digits, radix) {
                            word.push(char::from_u32(code)?);
                            self.at += from + digits.len();
                            continue;
                        }
                    }
                    word.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        'e' | 'E' => '\u{1b}',
                        other => other,
                    });
                    self.at += 2;
                }
                character => {
                    word.push(character);
                    self.at += 1;
                }
            }
        }
    }

    /// `$(…)`, or `<(…)` and `>(…)`, kept as written: its parentheses,
    /// quotes and heredocs are its own. Only a `$(…)` that is nothing but
    /// `cat` reading a heredoc is replaced, by what it would print.
    fn substitution(&mut self, word: &mut String) -> Option<()> {
        let start = self.at;
        let arithmetic = self.peek(2) == Some('(');
        self.at += 2;
        let mut depth = 1;
        let mut pending = Vec::new();
        while depth > 0 {
            match self.peek(0)? {
                '(' => depth += 1,
                ')' => depth -= 1,
                '\\' => self.at += 1,
                '\'' => {
                    self.at += 1;
                    while self.peek(0)? != '\'' {
                        self.at += 1;
                    }
                }
                '"' => {
                    self.at += 1;
                    let mut ignored = String::new();
                    self.double_quoted(&mut ignored)?;
                    continue;
                }
                // A heredoc's body is not shell: its quotes and parentheses
                // are text, and it starts on the next line.
                '<' if !arithmetic && self.peek(1) == Some('<') && self.peek(2) == Some('<') => {
                    self.at += 3;
                    continue;
                }
                '<' if !arithmetic && self.peek(1) == Some('<') => {
                    self.at += 2;
                    let strip_tabs = self.peek(0) == Some('-');
                    if strip_tabs {
                        self.at += 1;
                    }
                    while matches!(self.peek(0), Some(' ' | '\t')) {
                        self.at += 1;
                    }
                    pending.push(self.heredoc(strip_tabs)?);
                    continue;
                }
                '\n' if !pending.is_empty() => {
                    self.at += 1;
                    let pending = std::mem::take(&mut pending);
                    self.read_bodies(pending);
                    continue;
                }
                _ => {}
            }
            self.at += 1;
        }
        let written: String = self.chars[start..self.at].iter().collect();
        let output = written
            .strip_prefix("$(")
            .filter(|_| !arithmetic && self.depth < MAX_NESTING)
            .and_then(|script| heredoc_output(&script[..script.len() - 1], self.depth + 1));
        word.push_str(output.as_deref().unwrap_or(&written));
        Some(())
    }

    /// `` `…` ``, kept as written.
    fn backticks(&mut self, word: &mut String) -> Option<()> {
        let start = self.at;
        self.at += 1;
        loop {
            match self.peek(0)? {
                '`' => break,
                '\\' => self.at += 2,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        word.extend(&self.chars[start..self.at]);
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(line: &str) -> Vec<Vec<String>> {
        commands(line)
            .expect("lexes")
            .into_iter()
            .map(|simple| simple.argv)
            .collect()
    }

    #[test]
    fn quoting_is_undone_and_redirections_and_pipes_are_set_aside() {
        assert_eq!(
            argv(r#"cagents send 95fcd1b9 "From the user: \"stop\" — it's done" 2>&1 | tail -1"#),
            vec![
                vec![
                    "cagents".to_owned(),
                    "send".into(),
                    "95fcd1b9".into(),
                    r#"From the user: "stop" — it's done"#.into()
                ],
                vec!["tail".into(), "-1".into()],
            ]
        );
        assert_eq!(
            argv("cd /repo && FOO=1 cagents send x 'a b' >/dev/null; echo $'one\\ntwo'"),
            vec![
                vec!["cd".to_owned(), "/repo".into()],
                vec!["cagents".into(), "send".into(), "x".into(), "a b".into()],
                vec!["echo".into(), "one\ntwo".into()],
            ]
        );
    }

    #[test]
    fn a_heredoc_is_the_stdin_of_the_command_that_opened_it() {
        let commands = commands(
            "cagents send abcd - <<'EOF' && echo done\nLine with $HOME\n  indented\nEOF\n",
        )
        .unwrap();
        assert_eq!(commands[0].argv, ["cagents", "send", "abcd", "-"]);
        assert_eq!(
            commands[0].stdin,
            Stdin::Text("Line with $HOME\n  indented\n".into())
        );
        assert_eq!(commands[1].argv, ["echo", "done"]);
        let piped = super::commands("cat <<EOF | cagents ask parent -\nhi\nEOF").unwrap();
        assert_eq!(piped[0].stdin, Stdin::Text("hi\n".into()));
        assert_eq!(piped[1].stdin, Stdin::Pipe);
        let herestring = super::commands("cagents send a - <<< \"hello there\"").unwrap();
        assert_eq!(herestring[0].stdin, Stdin::Text("hello there\n".into()));
    }

    #[test]
    fn shell_wrappers_are_unwrapped_and_expansions_are_kept_as_written() {
        assert_eq!(
            argv(r#"/bin/bash -lc "cagents send \"$PEER\" \"see $(git rev-parse HEAD)\"""#),
            vec![vec![
                "cagents".to_owned(),
                "send".into(),
                "$PEER".into(),
                "see $(git rev-parse HEAD)".into()
            ]]
        );
        assert_eq!(
            argv("sh -c 'cagents whoami' # comment"),
            vec![vec!["cagents".to_owned(), "whoami".into()]]
        );
    }

    #[test]
    fn a_heredoc_substituted_into_an_argument_is_its_value() {
        let line =
            "cagents send peer \"$(cat <<'EOF'\nIt's done (mostly).\nSee \"notes\".\nEOF\n)\" 2>&1";
        assert_eq!(
            argv(line),
            vec![vec![
                "cagents".to_owned(),
                "send".into(),
                "peer".into(),
                "It's done (mostly).\nSee \"notes\".".into()
            ]]
        );
        // Anything else substituted stays as written.
        assert_eq!(
            argv("cagents send peer \"$(cat notes.md)\" $((1 << 2))"),
            vec![vec![
                "cagents".to_owned(),
                "send".into(),
                "peer".into(),
                "$(cat notes.md)".into(),
                "$((1 << 2))".into()
            ]]
        );
        assert_eq!(
            argv("diff <(cagents inbox) expected"),
            vec![vec![
                "diff".to_owned(),
                "<(cagents inbox)".into(),
                "expected".into()
            ]]
        );
    }

    #[test]
    fn a_line_says_which_commands_it_runs_and_how_often() {
        // A loop's or a conditional's body runs any number of times.
        for line in [
            "for s in a b; do\n  cagents send \"$s\" hi\ndone",
            "if ready; then\n  cagents send x hi\nfi",
            "{ cagents send x hi; }",
        ] {
            assert_eq!(commands(line), None, "{line:?}");
        }
        let guarded = commands("true || cagents send x hi && echo sent").unwrap();
        assert_eq!(
            guarded
                .iter()
                .map(|simple| simple.guarded)
                .collect::<Vec<_>>(),
            [false, true, false]
        );
        let continued = commands("echo hi |\ncagents send x -").unwrap();
        assert_eq!(continued[1].stdin, Stdin::Pipe);
        assert_eq!(
            argv("cagents send x hi >& /dev/null 2>&1 <& 0"),
            vec![vec![
                "cagents".to_owned(),
                "send".into(),
                "x".into(),
                "hi".into()
            ]]
        );
    }

    #[test]
    fn a_wrapper_lends_its_script_its_redirections_pipe_and_guard() {
        let written = commands("bash -lc 'cat a.rs; head b.rs' > out.txt").unwrap();
        assert!(written.iter().all(|simple| simple.writes));
        let quiet = commands("bash -lc 'cat a.rs' 2>/dev/null").unwrap();
        assert!(!quiet[0].writes);
        let guarded = commands("make || sh -c 'cat log; tail err'").unwrap();
        assert_eq!(
            guarded
                .iter()
                .map(|simple| simple.guarded)
                .collect::<Vec<_>>(),
            [false, true, true]
        );
        let piped = commands("rg foo | bash -c 'cat; wc -l'").unwrap();
        assert_eq!(piped[1].stdin, Stdin::Pipe);
        assert_eq!(piped[2].stdin, Stdin::Unknown);
        let fed = commands("bash -c 'cagents send x -' <<< hello").unwrap();
        assert_eq!(fed[0].stdin, Stdin::Text("hello\n".into()));
    }

    /// A redirection with no command still creates or empties its file,
    /// and an assignment alone still runs what it substitutes.
    #[test]
    fn a_bare_redirection_or_assignment_is_told_beside_it() {
        let first = commands("> out.txt; cat a.rs").unwrap();
        assert_eq!(first.len(), 1);
        assert!(first[0].writes);
        assert!(commands("cat a.rs; >> log").unwrap()[0].writes);
        assert!(!commands("cat a.rs; < /dev/null").unwrap()[0].writes);
        let assigned = commands("SHA=$(git rev-parse HEAD); cagents send x \"$SHA\"").unwrap();
        assert_eq!(assigned[0].argv, ["cagents", "send", "x", "$SHA"]);
        assert!(assigned[0].runs_hidden);
        assert!(
            commands("X=1; cat a.rs")
                .unwrap()
                .iter()
                .all(|simple| !simple.runs_hidden)
        );
    }

    /// A substitution outside the command's words still runs.
    #[test]
    fn what_runs_outside_the_words_is_noted() {
        for line in [
            "X=$(touch f) cat a.rs",
            "cat a.rs < <(make)",
            "cat a.rs <<< \"$(rm x)\"",
            "cat <<EOF\n$(rm x)\nEOF",
            "LESSOPEN='|lesspipe %s' less a.rs",
            "bash -c 'cat a.rs' < <(make)",
        ] {
            let commands = commands(line).expect("lexes");
            assert!(commands.iter().any(|simple| simple.runs_hidden), "{line:?}");
        }
        let plain = commands("LC_ALL=C grep -n x a.rs < a.rs").unwrap();
        assert!(!plain[0].runs_hidden);
    }

    #[test]
    fn an_unterminated_quote_does_not_lex() {
        assert_eq!(commands("cagents send x \"oops"), None);
        assert_eq!(commands("echo $(unclosed"), None);
    }
    /// A loop is unrolled only where its word is read as the shell reads
    /// it: not inside single quotes, nor in a heredoc or here-string, whose
    /// quoting the words no longer keep.
    #[test]
    fn a_loop_unrolls_only_where_its_word_reads_as_the_shell_does() {
        let unrolled = |line: &str| {
            unrolled_commands(line).map(|simples| {
                simples
                    .into_iter()
                    .map(|simple| simple.argv)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            unrolled("for s in a b; do cagents send \"$s\" \"hi ${s}\"; done"),
            Some(vec![
                vec![
                    "cagents".to_owned(),
                    "send".into(),
                    "a".into(),
                    "hi a".into()
                ],
                vec![
                    "cagents".to_owned(),
                    "send".into(),
                    "b".into(),
                    "hi b".into()
                ],
            ])
        );
        for line in [
            "for s in a b; do cagents send '$s' hi; done",
            "for s in a b; do cagents send a - <<EOF\nHi $s\nEOF\ndone",
            "for s in a b; do cagents send a - <<< \"Hi $s\"; done",
        ] {
            assert_eq!(unrolled(line), None, "{line}");
        }
        // A heredoc that does not name the word is the same each pass.
        assert_eq!(
            unrolled("for s in a b; do cagents send \"$s\" - <<'EOF'\nHi\nEOF\ndone")
                .map(|passes| passes.len()),
            Some(2)
        );
        // A loop of more passes than a card would read well is left as
        // written.
        let words = |count: usize| (0..count).map(|at| format!("s{at} ")).collect::<String>();
        let looped = |count| format!("for s in {}; do cagents send \"$s\" hi; done", words(count));
        assert_eq!(
            unrolled(&looped(MAX_UNROLLED)).map(|passes| passes.len()),
            Some(MAX_UNROLLED)
        );
        assert_eq!(unrolled(&looped(MAX_UNROLLED + 1)), None);
        // Background work is marked.
        assert!(commands("sleep 1 & cagents whoami").unwrap()[0].background);
    }

    #[test]
    fn a_character_can_be_written_as_its_code() {
        assert_eq!(
            argv(r"echo $'\x63d \143d \u00e9 \U1F600 \x \0'"),
            [["echo", "cd cd \u{e9} \u{1f600} x \0"]]
        );
    }

    /// Only a full path written out is told; anything else that can move the
    /// shell or Git leaves the place unknown.
    #[test]
    fn a_line_acts_where_it_certainly_goes() {
        let folder = |path: &str| Place::Folder(path.into());
        let also = |path: &str| Place::Also(path.into());
        for (line, expected) in [
            ("git reset --hard", Place::Start),
            ("echo \"cd /home/m\" && rm -rf build", Place::Start),
            ("X=1 npm test 2>&1 | tail -5", Place::Start),
            ("grep -C 3 todo /home/m/shop", Place::Start),
            ("bash -c 'git reset --hard'", Place::Start),
            ("bash -lc 'npm test' < /dev/null", Place::Start),
            (
                "bash -lc 'cd /home/m/shop && npm test' < /dev/null 2>&1",
                folder("/home/m/shop"),
            ),
            ("echo $HOME; exit $?", Place::Start),
            (
                "curl -d '{\"a\": 1, \"b\": 2}' localhost && awk '{print $1, $2}' a",
                Place::Start,
            ),
            ("git add src/alias.ts a.{js,ts}", Place::Start),
            (
                "bash -lc 'cd /home/m/shop && git reset --hard'",
                folder("/home/m/shop"),
            ),
            (
                "sh -c \"bash -c 'cd /home/m/shop && git diff'\" 2>&1",
                folder("/home/m/shop"),
            ),
            (
                "cd /home/m/shop && bash -c 'git diff' | git apply",
                folder("/home/m/shop"),
            ),
            ("cd /home/m/shop", folder("/home/m/shop")),
            ("$'c\\x64' /home/m/shop && ls", folder("/home/m/shop")),
            (
                "cd /home/m/shop && git reset --hard",
                folder("/home/m/shop"),
            ),
            (
                "cd \"/home/m/my shop\" && git add . && git reset --hard | tail -1",
                folder("/home/m/my shop"),
            ),
            (
                "cd /home/m && git -C /home/m reset --hard",
                folder("/home/m"),
            ),
            ("git -C /home/m/shop reset --hard", also("/home/m/shop")),
            ("git -C'/home/m/shop' reset --hard", also("/home/m/shop")),
            (
                "git -C /home/m/shop fetch && /usr/bin/git -C /home/m/shop reset --hard",
                also("/home/m/shop"),
            ),
        ] {
            assert_eq!(place(line), expected, "{line}");
        }
        for start in [
            "cd /home/m && cd shop",
            "cd .. && cd ../shop",
            "cd shop",
            "cd /home/m/../shop",
            "cd ${HOME}/shop",
            "cd \"$HOME\"/shop",
            "cd \"$(git rev-parse --git-common-dir)/..\"",
            "cd `dirname /home/m/shop/x`",
            "cd $OLDPWD",
            "cd -",
            "cd",
            "cd ~/shop",
            "cd ~/sh*",
            "cd -P /home/m/shop",
            "builtin cd /home/m/shop",
            "pushd /home/m/shop",
            "popd",
            "D=/home/m/shop; cd $D",
            "$GO /home/m/shop",
            "X=cd; command $X /home/m/shop",
            "X=cd; time $X /home/m/shop",
            "{cd,/home/m/shop}",
            "command {cd,/home/m/shop}",
            "bash -c 'cd /home/m/shop'",
            ". ./go.sh",
            "source go.sh",
            "eval 'cd /home/m/shop'",
            "export GIT_DIR=/home/m/shop/.git",
            "echo 'cd /home/m/shop' | sh",
        ] {
            let line = format!("{start} && git reset --hard");
            assert_eq!(place(&line), Place::Unknown, "{line}");
        }
        for line in [
            "cd /home/m/shop; git reset --hard",
            "cd /home/m/shop || git reset --hard",
            "cd /home/m/shop && true; git reset --hard",
            "cd /home/m/shop & git reset --hard",
            "(cd /home/m/shop && npm test) && git reset --hard",
            "npm test && cd /home/m/shop && git reset --hard",
            "cd /home/m/shop && git -C /home/m/site reset --hard",
            "bash -c 'cd /home/m/shop && git diff' | git apply",
            "bash -c 'cd /home/m/shop && git diff'; git reset --hard",
            "bash -c 'X=cd; $X /home/m/shop && git reset --hard'",
            "bash -c sh <<'EOF'\ncd ../.. && git reset --hard\nEOF",
            "bash -c 'cat a; sh' < go.sh",
            "bash -c sh <<< 'cd ../.. && git reset --hard'",
            "GIT_DIR=/home/m/shop/.git bash -c 'git reset --hard'",
            "X=git; nohup $X -C /home/m/shop reset --hard",
            "git -c alias.x='!cd /home/m/shop && git reset --hard' x",
            "git -C ../../shop reset --hard",
            "git -C../../shop reset --hard",
            "git -C \"$MAIN\" reset --hard",
            "git -C $(pwd) reset --hard",
            "git -C /home/m/shop fetch && git -C /home/m/site reset --hard",
            "git --git-dir=/home/m/shop/.git reset --hard",
            "git --work-tree /home/m/shop reset --hard",
            "git -c core.worktree=/home/m/shop reset --hard",
            "GIT_DIR=/home/m/shop/.git git reset --hard",
            "GIT_WORK_TREE=/home/m/shop git reset --hard",
            "env -C ../shop git reset --hard",
            "env --chdir=/home/m/shop git reset --hard",
            "bash <<'EOF'\ncd /home/m/shop\ngit reset --hard\nEOF",
            "for d in /home/m/shop; do git -C $d reset --hard; done",
            "git reset --hard \"",
        ] {
            assert_eq!(place(line), Place::Unknown, "{line}");
        }
    }
}
