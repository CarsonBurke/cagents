//! A shell command as a reader would describe it.
//!
//! Claude runs almost everything through one shell tool, so a transcript
//! row titled from the command alone reads "Ran cd /home/me/repo && sed -n
//! 170,262p src/report.rs". The `cd` into the directory the conversation
//! already works in takes most of the line, and the command was a read, not
//! a run. Codex's own command parser makes the same distinction for its
//! rows. This does it for any provider's commands, without running
//! anything:
//!
//! - a leading `cd DIR &&` (or `;`) is taken off what the row shows, and
//!   kept as the directory the rest ran in;
//! - a command that only reads files (`cat`, `sed -n`, `head`, `tail`,
//!   `nl`, …) is a read of those files, one that only searches (`rg`,
//!   `grep`, …) is a search, and one that only lists (`ls`, `find`, `fd`,
//!   `tree`, `rg --files`) is a listing. Setup (`cd`, `echo`, `|| true`) and
//!   what trims their output through a pipe (`| head -50`, `| wc -l`) don't
//!   change what they did;
//! - anything else is a command that ran.
//!
//! The item is untouched: an opened row still shows the exact command, and
//! Copy takes it whole.

use super::shell::{self, Simple, Stdin};

/// What a command did, and what of it a row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// Where a leading `cd` moved before the rest ran, as written: absolute,
    /// relative to the command's own directory, or from `~`.
    pub directory: Option<String>,
    /// The command without that leading `cd`.
    pub shown: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Anything that is not only reading, searching or listing.
    Run,
    /// The files it read, as written, in order and without repeats.
    Read(Vec<String>),
    /// What it searched for, and where, when it said.
    Search { query: String, path: Option<String> },
    /// The directory it listed, when it named one.
    List(Option<String>),
}

/// `command` as a reader would describe it.
pub fn read(command: &str) -> Reading {
    let (directory, shown) = strip_leading_cd(command.trim());
    let kind = shell::commands(shown)
        .and_then(|simples| classify(&simples))
        .unwrap_or(Kind::Run);
    Reading {
        directory,
        shown: shown.to_owned(),
        kind,
    }
}

/// Whether a line still being written is already known to run something,
/// whatever follows. Each answer rests on a part of the line that is whole,
/// so once true it stays true as the line grows, and [`read`] then says the
/// same of the whole line.
pub fn surely_runs(line: &str) -> bool {
    runs_first(line)
        || line
            .char_indices()
            .filter(|(_, mark)| matches!(mark, ';' | '&' | '|' | '\n'))
            .any(|(at, mark)| runs_by(&line[..at], mark, &line[at + 1..]))
}

/// Whether what a line says up to `mark` ran something, or what starts just
/// after it does.
fn runs_by(before: &str, mark: char, after: &str) -> bool {
    // An escaped mark is part of a word, and `2>&1` or `>|` a redirection.
    if before.ends_with(['\\', '>', '<']) {
        return false;
    }
    // Nothing in a comment runs until its line ends.
    let written = before.rsplit('\n').next().unwrap_or_default();
    if mark != '\n' && written.split_whitespace().any(|word| word.starts_with('#')) {
        return false;
    }
    // Inside a quote, the line up to here does not lex.
    let (_, shown) = strip_leading_cd(before.trim());
    let Some(simples) = shell::commands(shown) else {
        return false;
    };
    if classify(&simples) == Some(Kind::Run) {
        return true;
    }
    // What reads a pipe may only trim it, and a heredoc's lines are not
    // commands.
    let before = before.trim_end();
    let piped = match mark {
        '|' => !after.starts_with('|') && !before.ends_with('|'),
        _ => before.ends_with('|') && !before.ends_with("||"),
    };
    !piped
        && !before.contains("<<")
        && runs_first(after.trim_start_matches([';', '&', '|', ' ', '\t', '\n']))
}

/// Whether the first program `line` names is written out and always runs
/// something, rather than one that may only look, print or set up, or a
/// shell whose script says what it does.
fn runs_first(line: &str) -> bool {
    // A word that nothing ends yet may still grow.
    let whole = |text| word(text).filter(|(_, after)| !after.is_empty());
    let (_, mut rest) = strip_leading_cd(line.trim_start());
    while let Some((first, after)) = whole(rest) {
        let after = after.trim_start_matches([' ', '\t']);
        if shell::is_assignment(&first) {
            rest = after;
            continue;
        }
        let second = |looks: &str| whole(after).is_some_and(|(second, _)| second != looks);
        return match first.rsplit('/').next().unwrap_or_default() {
            "" | "cd" | "pushd" | "popd" | "echo" | "printf" | "true" | ":" | "export" | "set"
            | "sh" | "bash" | "zsh" | "dash" | "ksh" | "cat" | "bat" | "batcat" | "less"
            | "more" | "head" | "tail" | "nl" | "rg" | "grep" | "egrep" | "fgrep" | "ag"
            | "ack" | "ls" | "tree" | "eza" | "exa" | "find" | "fd" | "fdfind" => false,
            // `sed` prints with `-n` and otherwise edits.
            "sed" => second("-n"),
            "git" => second("grep"),
            program => !program.starts_with('#'),
        };
    }
    false
}

/// The directory a line's leading `cd DIR &&` or `cd DIR;` moves to, and
/// the line after it. Several are followed, as `cd a && cd b && make` moves
/// to `a/b`. A `cd` with nothing after it is the whole command.
fn strip_leading_cd(line: &str) -> (Option<String>, &str) {
    let mut directory: Option<String> = None;
    let mut rest = line;
    while let Some((target, after)) = leading_cd(rest) {
        directory = Some(match directory {
            Some(before) if !target.starts_with(['/', '~']) => format!("{before}/{target}"),
            _ => target,
        });
        rest = after;
    }
    (directory, rest)
}

/// One leading `cd DIR` followed by `&&` or `;` and more of the line.
fn leading_cd(line: &str) -> Option<(String, &str)> {
    let after = line.strip_prefix("cd")?;
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let after = after.trim_start_matches([' ', '\t']);
    let (target, after) = word(after)?;
    let after = after.trim_start_matches([' ', '\t']);
    let after = after
        .strip_prefix("&&")
        .or_else(|| after.strip_prefix(';'))?
        .trim_start();
    // `cd -` goes back, and `cd` with no directory goes home: neither says
    // where it went.
    (!after.is_empty() && !target.is_empty() && target != "-").then_some((target, after))
}

/// A shell word at the start of `text`, unquoted, and the text after it.
/// `None` where the word holds an expansion, whose value the line does not
/// show, or a quote it never closes.
fn word(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut characters = text.char_indices().peekable();
    while let Some(&(at, character)) = characters.peek() {
        match character {
            ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => {
                return Some((value, &text[at..]));
            }
            '$' | '`' => return None,
            '\'' => {
                characters.next();
                loop {
                    let (_, quoted) = characters.next()?;
                    if quoted == '\'' {
                        break;
                    }
                    value.push(quoted);
                }
            }
            '"' => {
                characters.next();
                loop {
                    let (_, quoted) = characters.next()?;
                    match quoted {
                        '"' => break,
                        '$' | '`' => return None,
                        '\\' => value.push(characters.next()?.1),
                        quoted => value.push(quoted),
                    }
                }
            }
            '\\' => {
                characters.next();
                value.push(characters.next()?.1);
            }
            character => {
                characters.next();
                value.push(character);
            }
        }
    }
    Some((value, ""))
}

/// One simple command's part in what the line did.
enum Part {
    /// Moves, prints or always succeeds; what the line did is elsewhere.
    Setup,
    Read(Vec<String>),
    Search {
        query: String,
        path: Option<String>,
    },
    List(Option<String>),
    Run,
}

/// What `simples` did together; `None` where they only set up or printed.
fn classify(simples: &[Simple]) -> Option<Kind> {
    let mut read = Vec::<String>::new();
    let mut search = None;
    let mut listed = None;
    let mut parts = 0;
    for (at, simple) in simples.iter().enumerate() {
        // A command that writes a file, or runs what the line does not
        // show, did more than look; and a later `cd` moves what follows
        // somewhere the row would not say.
        if simple.writes
            || simple.runs_hidden
            || simple.argv.iter().any(|word| shell::substitutes(word))
            || (at > 0 && matches!(program(simple), "cd" | "pushd" | "popd"))
        {
            return Some(Kind::Run);
        }
        let part = if simple.stdin == Stdin::Pipe {
            // Reading another command's output through a pipe only trims
            // what that command found.
            if trims(simple) {
                continue;
            }
            Part::Run
        } else {
            part(simple)
        };
        match part {
            Part::Setup => continue,
            // One that may not have run says nothing the line surely did.
            _ if simple.guarded => return Some(Kind::Run),
            Part::Run => return Some(Kind::Run),
            Part::Read(files) => {
                for file in files {
                    if !read.contains(&file) {
                        read.push(file);
                    }
                }
            }
            Part::Search { query, path } => {
                if search.is_some() {
                    return Some(Kind::Run);
                }
                search = Some((query, path));
            }
            Part::List(path) => {
                if listed.is_some() {
                    return Some(Kind::Run);
                }
                listed = Some(path);
            }
        }
        parts += 1;
    }
    // Exploring of more than one kind, as `ls && cat a`, is told as the
    // command it was rather than as half of what it did.
    if parts == 0 {
        return None;
    }
    Some(match (read.is_empty(), search, listed) {
        (false, None, None) => Kind::Read(read),
        (true, Some((query, path)), None) => Kind::Search { query, path },
        (true, None, Some(path)) if parts == 1 => Kind::List(path),
        _ => Kind::Run,
    })
}

/// The program `simple` runs, by its name rather than its path.
fn program(simple: &Simple) -> &str {
    simple
        .argv
        .first()
        .and_then(|program| program.rsplit('/').next())
        .unwrap_or_default()
}

fn part(simple: &Simple) -> Part {
    let arguments = &simple.argv[1..];
    match program(simple) {
        "cd" | "pushd" | "popd" | "echo" | "printf" | "true" | ":" | "export" | "set" => {
            Part::Setup
        }
        // A pager can be told to start another program or to log to a file.
        "bat" | "batcat" | "less" | "more"
            if arguments.iter().any(|argument| starts_or_logs(argument)) =>
        {
            Part::Run
        }
        "cat" | "bat" | "batcat" | "less" | "more" => files(arguments, &[]),
        // `head -n 40 FILE`, `head -40 FILE`.
        "head" | "tail" => files(arguments, &["-n", "-c", "--lines", "--bytes"]),
        "nl" => files(arguments, &["-b", "-s", "-v", "-w", "-i"]),
        // `sed -n 170,262p FILE` prints a range; any other script edits,
        // as does any other flag, such as `-i`, which rewrites the file.
        "sed" => match arguments {
            [flag, script, rest @ ..]
                if flag == "-n"
                    && is_print_range(script)
                    && !rest.is_empty()
                    && rest.iter().all(|argument| !argument.starts_with('-')) =>
            {
                files(rest, &[])
            }
            _ => Part::Run,
        },
        "rg" | "grep" | "egrep" | "fgrep" | "ag" | "ack" => searched(program(simple), arguments),
        "git" if arguments.first().is_some_and(|sub| sub == "grep") => {
            searched("git grep", &arguments[1..])
        }
        // `tree -o FILE` writes its listing.
        "tree" if arguments.iter().any(|argument| argument == "-o") => Part::Run,
        "ls" | "tree" | "eza" | "exa" => match operands(arguments, &["-I", "-L", "--ignore"]) {
            Some(paths) if paths.len() <= 1 => Part::List(paths.into_iter().next()),
            _ => Part::Run,
        },
        // `find PATH -name …` lists; one that runs or deletes does not.
        "find" => {
            if arguments.iter().any(|argument| {
                matches!(
                    argument.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-delete"
                        | "-ok"
                        | "-okdir"
                        | "-fprint"
                        | "-fprint0"
                        | "-fprintf"
                        | "-fls"
                )
            }) {
                return Part::Run;
            }
            let path = arguments
                .first()
                .filter(|first| !first.starts_with('-') && !first.starts_with('('))
                .cloned();
            Part::List(path)
        }
        // One that runs a command on what it finds does not only list,
        // including through `-x` among other short flags, as `-Hx`.
        "fd" | "fdfind"
            if arguments.iter().any(|argument| {
                argument.starts_with("--exec")
                    || short_flags(argument).is_some_and(|flags| flags.contains(['x', 'X']))
            }) =>
        {
            Part::Run
        }
        "fd" | "fdfind" => match operands(
            arguments,
            &[
                "-e",
                "-t",
                "-E",
                "-d",
                "--type",
                "--extension",
                "--exclude",
                "--max-depth",
            ],
        ) {
            Some(operands) if operands.len() <= 2 => Part::List(operands.get(1).cloned()),
            _ => Part::Run,
        },
        _ => Part::Run,
    }
}

/// Whether `script` is a `sed -n` print of a line or a range, as `5p`,
/// `170,262p` or `$p`.
fn is_print_range(script: &str) -> bool {
    let Some(range) = script.strip_suffix('p') else {
        return false;
    };
    !range.is_empty()
        && range.split(',').all(|bound| {
            bound == "$" || (!bound.is_empty() && bound.bytes().all(|byte| byte.is_ascii_digit()))
        })
}

/// The letters of a group of short flags, as `uo` in `-uo`.
fn short_flags(argument: &str) -> Option<&str> {
    argument
        .strip_prefix('-')
        .filter(|flags| !flags.is_empty() && !flags.starts_with('-'))
}

/// Whether a pager's or a viewer's `argument` has it start a program or
/// write a log: `--pager`, less's `-o`/`-O`/`--log-file`, or a preprocessor.
fn starts_or_logs(argument: &str) -> bool {
    argument.starts_with("--pager")
        || argument.starts_with("--log-file")
        || argument.starts_with("--LOG-FILE")
        || short_flags(argument).is_some_and(|flags| flags.contains(['o', 'O']))
}

/// Whether `script` stops after a line, as `20q` does.
fn is_quit(script: &str) -> bool {
    script
        .strip_suffix('q')
        .is_some_and(|line| !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Whether `script` is a single substitution, as `s/a/b/g`, that only
/// rewrites the text passing through: without the `w` flag, which writes a
/// file, or `e`, which runs the result as a command.
fn is_substitution(script: &str) -> bool {
    let mut characters = script.chars();
    if characters.next() != Some('s') {
        return false;
    }
    let Some(delimiter) = characters.next().filter(|delimiter| {
        !delimiter.is_alphanumeric() && !matches!(delimiter, '\\' | '\n' | ' ')
    }) else {
        return false;
    };
    let mut parts = 0;
    while parts < 2 {
        match characters.next() {
            Some('\\') => {
                characters.next();
            }
            Some(character) if character == delimiter => parts += 1,
            Some(_) => {}
            None => return false,
        }
    }
    characters
        .all(|flag| matches!(flag, 'g' | 'p' | 'i' | 'I' | 'm' | 'M') || flag.is_ascii_digit())
}

/// The operands of `arguments`, past flags; `valued` flags take the
/// argument after them. `None` where an operand is `-` (standard input).
fn operands(arguments: &[String], valued: &[&str]) -> Option<Vec<String>> {
    let mut operands = Vec::new();
    let mut arguments = arguments.iter();
    let mut flags = true;
    while let Some(argument) = arguments.next() {
        if flags && argument == "--" {
            flags = false;
        } else if flags && argument.starts_with('-') && argument.len() > 1 {
            if valued.contains(&argument.as_str()) {
                arguments.next();
            }
        } else if argument == "-" {
            return None;
        } else {
            operands.push(argument.clone());
        }
    }
    Some(operands)
}

/// A read of the files among `arguments`. One with no file reads standard
/// input, which says nothing about what it read.
fn files(arguments: &[String], valued: &[&str]) -> Part {
    match operands(arguments, valued) {
        Some(files) if !files.is_empty() => Part::Read(files),
        _ => Part::Run,
    }
}

/// Whether `argument` has the search `program` start another program.
fn starts_program(program: &str, argument: &str) -> bool {
    (program == "rg" && (argument == "--pre" || argument.starts_with("--pre=")))
        || argument.starts_with("--pager")
        || argument.starts_with("--open-files-in-pager")
        || (program == "git grep" && argument.starts_with("-O"))
}

/// What a search program looked for, and where.
fn searched(program: &str, arguments: &[String]) -> Part {
    // Flags of `rg` and `grep` that take the argument after them.
    const VALUED: &[&str] = &[
        "-A",
        "-B",
        "-C",
        "-m",
        "-g",
        "-t",
        "-f",
        "--glob",
        "--type",
        "--type-not",
        "--max-count",
        "--context",
        "--after-context",
        "--before-context",
        "--include",
        "--exclude",
        "--exclude-dir",
        "--max-columns",
        "--threads",
        "--sort",
        "--sortr",
        "--replace",
        "--iglob",
        "--pre-glob",
        "--ignore-file",
        "--engine",
        "--encoding",
    ];
    // Those of `rg` alone; to grep, `-r` and `-T` are flags of their own
    // and `--color` takes its value only after `=`.
    const RG_VALUED: &[&str] = &["-r", "-T", "-j", "-M", "--color"];
    let rg = program == "rg";
    let valued =
        |argument: &str| VALUED.contains(&argument) || (rg && RG_VALUED.contains(&argument));
    let mut pattern = None;
    let mut operands = Vec::new();
    let mut arguments = arguments.iter();
    let mut flags = true;
    while let Some(argument) = arguments.next() {
        if flags && argument == "--" {
            flags = false;
        } else if flags && starts_program(program, argument) {
            // `rg --pre CMD` runs CMD on every file it searches; a pager,
            // or `git grep -O`, opens what was found in another program.
            return Part::Run;
        } else if flags && (argument == "-e" || argument == "--regexp") {
            pattern = arguments.next().cloned();
        } else if flags && argument == "--files" && program == "rg" {
            // `rg --files [PATH]` lists files rather than searching them.
            let rest: Vec<String> = arguments.cloned().collect();
            if rest
                .iter()
                .any(|argument| argument == "--pre" || argument.starts_with("--pre="))
            {
                return Part::Run;
            }
            let valued: Vec<&str> = VALUED.iter().chain(RG_VALUED).copied().collect();
            return match self::operands(&rest, &valued) {
                Some(paths) if paths.len() <= 1 => Part::List(paths.into_iter().next()),
                _ => Part::Run,
            };
        } else if flags && argument.starts_with('-') && argument.len() > 1 {
            if valued(argument) {
                arguments.next();
            }
        } else {
            operands.push(argument.clone());
        }
    }
    let mut operands = operands.into_iter();
    let Some(query) = pattern.or_else(|| operands.next()) else {
        return Part::Run;
    };
    let paths: Vec<String> = operands.collect();
    match paths.as_slice() {
        [] => Part::Search { query, path: None },
        [path] => Part::Search {
            query,
            path: Some(path.clone()),
        },
        _ => Part::Search {
            query,
            path: Some(paths.join(" ")),
        },
    }
}

/// Whether `simple`, reading another command's output through a pipe, only
/// trims, counts, sorts or filters it.
fn trims(simple: &Simple) -> bool {
    match program(simple) {
        // `sort -o FILE` (also `-uo FILE`, `-oFILE`) writes, and
        // `--compress-program` runs a program; awk is a language that can.
        "sort" => !simple.argv[1..].iter().any(|argument| {
            argument.starts_with("--output")
                || argument.starts_with("--compress-program")
                || short_flags(argument).is_some_and(|flags| flags.contains('o'))
        }),
        // `uniq IN OUT` writes OUT.
        "uniq" => match operands(&simple.argv[1..], &["-f", "-s", "-w"]) {
            Some(operands) => operands.is_empty(),
            None => {
                simple.argv[1..]
                    .iter()
                    .filter(|argument| !argument.starts_with('-'))
                    .count()
                    == 0
            }
        },
        "head" | "tail" | "wc" | "cut" | "tr" | "column" | "nl" | "cat" | "fold" | "fmt" | "jq" => {
            true
        }
        // A filter over what was piped in names no file of its own, and
        // starts no program.
        "grep" | "rg" | "egrep" | "fgrep" => {
            !simple.argv[1..]
                .iter()
                .any(|argument| starts_program(program(simple), argument))
                && operands(&simple.argv[1..], &["-A", "-B", "-C", "-m", "-e"])
                    .is_some_and(|operands| operands.len() <= 1)
        }
        // A print range or a plain substitution; a script can also write a
        // file or run a command.
        "sed" => match &simple.argv[1..] {
            [script] => is_print_range(script) || is_quit(script) || is_substitution(script),
            [flag, script] if flag == "-n" => is_print_range(script),
            [flag, script] if flag == "-E" || flag == "-r" => is_substitution(script),
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(command: &str) -> Kind {
        read(command).kind
    }

    fn files(names: &[&str]) -> Kind {
        Kind::Read(names.iter().map(|name| (*name).to_owned()).collect())
    }

    #[test]
    fn a_leading_cd_is_taken_off_and_kept_as_the_directory() {
        let reading = read("cd /home/me/repo && sed -n 170,262p crates/models/src/report.rs");
        assert_eq!(reading.directory.as_deref(), Some("/home/me/repo"));
        assert_eq!(reading.shown, "sed -n 170,262p crates/models/src/report.rs");
        assert_eq!(reading.kind, files(&["crates/models/src/report.rs"]));

        let reading = read("cd '/home/me/my repo'; cargo test -p charts");
        assert_eq!(reading.directory.as_deref(), Some("/home/me/my repo"));
        assert_eq!(reading.shown, "cargo test -p charts");
        assert_eq!(reading.kind, Kind::Run);

        // Several, each from the last.
        let reading = read("cd /repo && cd crates/bot && cargo check");
        assert_eq!(reading.directory.as_deref(), Some("/repo/crates/bot"));
        assert_eq!(reading.shown, "cargo check");
    }

    #[test]
    fn a_cd_that_does_not_lead_or_says_nowhere_stays() {
        for command in [
            "cd /repo",
            "cd && ls",
            "cd - && ls",
            "cd \"$WORK\" && make",
            "which uv; cd /repo && make",
            "cdk deploy",
        ] {
            let reading = read(command);
            assert_eq!(reading.directory, None, "{command}");
            assert_eq!(reading.shown, command, "{command}");
        }
    }

    #[test]
    fn printing_files_is_reading_them() {
        assert_eq!(kind("cat Dockerfile"), files(&["Dockerfile"]));
        assert_eq!(kind("head -n 40 src/a.rs"), files(&["src/a.rs"]));
        assert_eq!(kind("tail -20 log.txt"), files(&["log.txt"]));
        assert_eq!(kind("nl -ba src/a.rs | sed -n 1,80p"), files(&["src/a.rs"]));
        assert_eq!(
            kind("sed -n 1,80p a.rs && sed -n '$p' b.rs"),
            files(&["a.rs", "b.rs"])
        );
        // Trimming what it printed, or saying what it reads first, does
        // not change what it did.
        assert_eq!(kind("cat a.rs | head -50"), files(&["a.rs"]));
        assert_eq!(
            kind("echo '--- a'; cat a.rs 2>&1 | wc -l"),
            files(&["a.rs"])
        );
        assert_eq!(kind("cat a.rs a.rs"), files(&["a.rs"]));
        // Edits and standard input are not reads.
        assert_eq!(kind("sed -i s/a/b/ a.rs"), Kind::Run);
        assert_eq!(kind("sed -n s/a/b/p a.rs"), Kind::Run);
        assert_eq!(kind("cat"), Kind::Run);
        assert_eq!(kind("cat - < a.rs"), Kind::Run);
        assert_eq!(kind("cat > a.rs"), Kind::Run);
    }

    /// Every prefix of a line that only looks leaves open what it does, and
    /// once a prefix runs something so does every longer one, and the whole.
    #[test]
    fn a_line_being_written_runs_once_it_surely_does() {
        let first = |line: &str| {
            let ends: Vec<usize> = line
                .char_indices()
                .map(|(at, _)| at)
                .chain([line.len()])
                .collect();
            let first = ends.iter().position(|&end| surely_runs(&line[..end]))?;
            assert!(
                ends[first..].iter().all(|&end| surely_runs(&line[..end])),
                "{line}"
            );
            assert_eq!(kind(line), Kind::Run, "{line}");
            Some(line[..ends[first]].to_owned())
        };
        for line in [
            "cat a.rs",
            "cd /home/me/repo && sed -n 1,80p a.rs",
            "echo '--- a; b'; cat a.rs 2>&1 | wc -l",
            "cat a.rs 2>/dev/null; cat b.rs",
            "LC_ALL=C rg -n 'a|b;c' src | sort -u",
            "grep -rn a\\|b src |\n sort -u",
            "git grep fn_name",
            "bash -lc 'cat a.rs'",
            "# Read it; then go on\ncat a.rs",
            "find crates -name '*.rs'",
            "ls",
        ] {
            assert_ne!(kind(line), Kind::Run, "{line}");
            assert_eq!(first(line), None, "{line}");
        }
        for (line, from) in [
            ("cargo test 'a b' && ls", "cargo "),
            (
                "cd crates && RUST_LOG=debug cargo test",
                "cd crates && RUST_LOG=debug cargo ",
            ),
            ("echo '== tests'; cargo test", "echo '== tests'; cargo "),
            ("cat a.rs && cargo test \"x y\"", "cat a.rs && cargo "),
            (
                "cat > t.py <<'EOF'\nx = 'a\nEOF\npython t.py",
                "cat > t.py <<'EOF'\n",
            ),
            ("sed -i s/a/b/ a.rs", "sed -i "),
            ("git diff --stat", "git diff "),
        ] {
            assert_eq!(first(line).as_deref(), Some(from), "{line}");
        }
    }

    #[test]
    fn searching_names_its_pattern_and_where() {
        assert_eq!(
            kind("rg -n 'post_report' crates --type rust"),
            Kind::Search {
                query: "post_report".into(),
                path: Some("crates".into()),
            }
        );
        assert_eq!(
            kind("grep -rn -e TODO -A 2 src"),
            Kind::Search {
                query: "TODO".into(),
                path: Some("src".into()),
            }
        );
        assert_eq!(
            kind("git grep fn_name"),
            Kind::Search {
                query: "fn_name".into(),
                path: None,
            }
        );
        assert_eq!(
            kind("rg -l needle | head -5"),
            Kind::Search {
                query: "needle".into(),
                path: None,
            }
        );
        // Two searches are a command that ran, not one search.
        assert_eq!(kind("rg a src; rg b src"), Kind::Run);
    }

    #[test]
    fn listing_names_its_directory() {
        assert_eq!(kind("ls -la assets/"), Kind::List(Some("assets/".into())));
        assert_eq!(kind("ls"), Kind::List(None));
        assert_eq!(kind("tree -L 2 src"), Kind::List(Some("src".into())));
        assert_eq!(
            kind("find crates -name '*.rs'"),
            Kind::List(Some("crates".into()))
        );
        assert_eq!(kind("rg --files src"), Kind::List(Some("src".into())));
        assert_eq!(kind("fd -e rs . src"), Kind::List(Some("src".into())));
        assert_eq!(kind("find . -name '*.tmp' -delete"), Kind::Run);
        assert_eq!(kind("ls a b"), Kind::Run);
    }

    /// A line that looks like reading but writes a file, runs a command on
    /// what it found, or runs what the line names only as text, ran.
    #[test]
    fn writing_or_running_more_is_not_reading() {
        for line in [
            "cat a.rs > b.rs",
            "sed -n 1,80p a > b",
            "rg foo src > hits.txt",
            "ls >> files.txt",
            "printf 'fn main() {}' > src/main.rs && cat src/main.rs",
            "fd -e tmp -x rm",
            "fd -e tmp --exec-batch rm",
            "find . -name '*.o' -fprint list",
            "tree -o tree.txt",
            "cat $(git ls-files)",
            "cat <(make)",
            "rg foo | sort -o out",
            "rg foo | awk '{ print > \"f\" }'",
            "true && cd src && cat a.rs",
            // A wrapper's redirection writes whatever its script prints.
            "bash -lc 'cat a.rs' > out.txt",
            "true || bash -c 'cat log'",
            "> out.txt; cat a.rs",
            // `-i` rewrites the file in place.
            "sed -n 1p -i a.rs",
            "sed -n 1,5p --in-place a.rs",
            // A sed script can write a file or run what it made.
            "rg foo | sed 'w hits'",
            "rg foo | sed 's/a/b/w hits'",
            "rg foo | sed 's/.*/rm &/e'",
            "rg foo | sed -n '1p;w hits'",
            // `--pre` runs a command on every file searched.
            "rg --pre ./decode foo src",
            "rg --pre=./decode foo",
            "rg --files --pre ./decode",
            // A substitution outside the words still runs.
            "X=$(touch f) cat a.rs",
            "X=$(make); cat a.rs",
            "cat a.rs < <(make)",
            "cat a.rs <<< \"$(rm x)\"",
            "grep foo < <(git log)",
            "LESSOPEN='|lesspipe %s' less a.rs",
            // Writes or starts a program through a piped filter.
            "rg foo | sort -uo out.txt",
            "rg foo | sort -oout.txt",
            "rg foo | sort --compress-program=gzip",
            "rg foo | uniq - out.txt",
            "rg foo | less -o log",
            "rg foo | rg --pre=./x -e bar",
            // Pagers and exec flags start programs.
            "fd -Hx rm",
            "git grep -Ovim foo",
            "git grep --open-files-in-pager=vim foo",
            "bat --pager 'sh -c x' a.rs",
            "less -O log a.rs",
            "ag --pager=sh foo",
        ] {
            assert_eq!(kind(line), Kind::Run, "{line}");
        }
        assert_eq!(kind("cat a.rs 2>/dev/null"), files(&["a.rs"]));
        assert_eq!(
            kind("rg foo src 2>&1 | head"),
            Kind::Search {
                query: "foo".into(),
                path: Some("src".into())
            }
        );
        assert_eq!(
            kind("rg --files -g '*.rs' src"),
            Kind::List(Some("src".into()))
        );
        for line in [
            "rg foo src | sort -u | uniq -c",
            "LC_ALL=C rg foo src",
            "rg foo src | sed -n 1,20p",
            "rg foo src | sed 20q",
            "rg foo src | sed 's|/home/me/||g'",
            "rg foo src | sed -E 's/[0-9]+/N/'",
        ] {
            assert_eq!(
                kind(line),
                Kind::Search {
                    query: "foo".into(),
                    path: Some("src".into())
                },
                "{line}"
            );
        }
        // To grep, `-r` searches directories rather than taking a value.
        for line in ["grep -r TODO src", "grep -R -T --color TODO src"] {
            assert_eq!(
                kind(line),
                Kind::Search {
                    query: "TODO".into(),
                    path: Some("src".into())
                },
                "{line}"
            );
        }
        assert_eq!(
            kind("rg -r X foo src"),
            Kind::Search {
                query: "foo".into(),
                path: Some("src".into())
            }
        );
    }

    #[test]
    fn anything_else_ran() {
        for command in [
            "cargo test -p charts",
            "which pyftsubset; python3 -c \"import fontTools\"",
            "git remote -v | head -2; grep -n worktrees .gitignore",
            "ls src && cat a.rs",
            "cat a.rs || cargo build",
            "cat a.rs | python3 tool.py",
            "for f in *.rs; do cat $f; done",
            "cat 'unterminated",
        ] {
            assert_eq!(kind(command), Kind::Run, "{command}");
        }
    }
}
