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
//! - what only sets a command up is taken off the front of what the row
//!   shows: `export`, `NAME=value`, `set`, `source` and comments, and a `cd`,
//!   which is kept as the directory the rest ran in. A line that does nothing
//!   else is shown as it is;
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

use super::shell::{self, Opening, Simple, Stdin};

/// What a command did, and what of it a row shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reading {
    /// Where a leading `cd` moved before the rest ran, as written: absolute,
    /// relative to the command's own directory, from `~`, or by an expansion
    /// whose value the line does not show; see [`expands`].
    pub directory: Option<String>,
    /// The command without that `cd` and what else only sets it up.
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
    let line = command.trim();
    let Work {
        directory,
        skipped,
        shown,
    } = work(line);
    let kind = shell::commands(line)
        .and_then(|simples| simples.get(skipped..).map(classify))
        .unwrap_or(Kind::Run);
    Reading {
        directory,
        shown: shown.to_owned(),
        kind,
    }
}

/// Whether `path` holds an expansion, whose value the line does not show.
pub fn expands(path: &str) -> bool {
    path.contains(['$', '`'])
}

/// What a line does once it is set up.
#[derive(Default)]
struct Work<'a> {
    /// See [`Reading::directory`].
    directory: Option<String>,
    /// How many leading simple commands the line opens with that only set up
    /// what follows, without expanding or running anything else, so
    /// classifying can start past them.
    skipped: usize,
    /// The line from the command that does its work.
    shown: &'a str,
}

/// `line` from the first command that does more than set up the ones after
/// it, or all of it where none does.
fn work(line: &str) -> Work<'_> {
    let whole = Work {
        shown: line,
        ..Work::default()
    };
    let mut work = Work::default();
    // The first line of setup whose value another command made.
    let mut made = None;
    let mut only_setup = true;
    let mut from = 0;
    let mut openings = shell::openings(line).peekable();
    while let Some(opening) = openings.next() {
        let Some(setup) = setup(&opening) else {
            // What made the value did the work where the rest only prints it,
            // as in `found=$(make check); echo "$found"`.
            let prints =
                matches!(opening.words.first(), Some(word) if word == "echo" || word == "printf");
            if prints && let Some(made) = made {
                return made;
            }
            work.shown = line[opening.starts.unwrap_or(from)..].trim_start();
            return work;
        };
        let mut next = opening.next;
        let mut fallback = None;
        match opening.ends {
            "&&" | ";" | "\n" => {}
            // `|| exit 1` says what to do where it failed.
            "||" if openings
                .peek()
                .is_some_and(|other| gives_up(other, matches!(setup, Setup::Moves(_)))) =>
            {
                fallback = openings.next();
                next = fallback.as_ref().map_or(next, |other| other.next);
            }
            "" => break,
            _ => {
                work.shown = line[opening.starts.unwrap_or(from)..].trim_start();
                return work;
            }
        }
        let hidden = opening.substitutes || opening.runs_hidden || opening.writes;
        match setup {
            Setup::Nothing => {}
            Setup::Moves(target) => {
                only_setup &= !expands(target) && !hidden;
                work.skipped += usize::from(only_setup);
                work.directory = Some(match work.directory.take() {
                    Some(before) if !target.starts_with(['/', '~']) && !expands(target) => {
                        format!("{before}/{target}")
                    }
                    _ => target.to_owned(),
                });
            }
            Setup::Sets => {
                only_setup &= !hidden;
                if opening.substitutes && made.is_none() {
                    made = Some(Work {
                        directory: work.directory.clone(),
                        skipped: work.skipped,
                        shown: line[from..].trim_start(),
                    });
                }
                if only_setup && !opening.words.is_empty() {
                    work.skipped += 1;
                }
            }
        }
        if let Some(other) = fallback {
            // `|| true` / `|| :` only ignores failure of a non-`cd` setup;
            // `|| exit 1` / `|| return` can abort, so classifying keeps it.
            let benign = matches!(other.words.first().map(String::as_str), Some("true" | ":"));
            only_setup &= benign && !other.substitutes && !other.runs_hidden && !other.writes;
            if only_setup && !other.words.is_empty() {
                work.skipped += 1;
            }
        }
        from = next;
    }
    whole
}

/// What a command that only sets up the ones after it does.
enum Setup<'a> {
    /// A blank line or a comment.
    Nothing,
    /// Moves to a directory.
    Moves(&'a str),
    /// Sets variables or the shell's own options.
    Sets,
}

fn setup(opening: &Opening) -> Option<Setup<'_>> {
    let mut words = opening.words.iter().map(String::as_str);
    match words.next() {
        None if opening.starts.is_some() => None,
        None if opening.assigns => Some(Setup::Sets),
        // Only a line of its own is blank, not what stands before a `(`.
        None => matches!(opening.ends, "\n" | "").then_some(Setup::Nothing),
        // `cd -` goes back, and `cd` with no directory goes home: neither
        // says where it went.
        Some("cd") => match (words.next(), words.next()) {
            (Some(target), None) if !target.is_empty() && !target.starts_with('-') => {
                Some(Setup::Moves(target))
            }
            _ => None,
        },
        Some("export" | "unset" | "set" | "shopt" | "source" | ".") => Some(Setup::Sets),
        Some(_) => None,
    }
}

/// Whether `opening`, after `||`, only says what to do where the setup before
/// it failed. After a `cd` that may be only to stop, as what follows would
/// otherwise run somewhere else.
fn gives_up(opening: &Opening, moved: bool) -> bool {
    matches!(opening.ends, ";" | "\n")
        && match opening.words.first().map(String::as_str) {
            Some("exit" | "return") => true,
            Some("true" | ":") => !moved,
            _ => false,
        }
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

fn classify(simples: &[Simple]) -> Kind {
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
            return Kind::Run;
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
            _ if simple.guarded => return Kind::Run,
            Part::Run => return Kind::Run,
            Part::Read(files) => {
                for file in files {
                    if !read.contains(&file) {
                        read.push(file);
                    }
                }
            }
            Part::Search { query, path } => {
                if search.is_some() {
                    return Kind::Run;
                }
                search = Some((query, path));
            }
            Part::List(path) => {
                if listed.is_some() {
                    return Kind::Run;
                }
                listed = Some(path);
            }
        }
        parts += 1;
    }
    // Exploring of more than one kind, as `ls && cat a`, is told as the
    // command it was rather than as half of what it did.
    match (read.is_empty(), search, listed) {
        (false, None, None) => Kind::Read(read),
        (true, Some((query, path)), None) => Kind::Search { query, path },
        (true, None, Some(path)) if parts == 1 => Kind::List(path),
        _ => Kind::Run,
    }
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
        "cd" | "pushd" | "popd" | "echo" | "printf" | "true" | ":" | "export" | "unset" | "set"
        | "shopt" | "source" | "." => Part::Setup,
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
        program @ ("ls" | "tree" | "eza" | "exa") => {
            // To `ls`, `-L` follows links; to the others it is a depth.
            let valued: &[&str] = if program == "ls" {
                &["-I", "--ignore"]
            } else {
                &["-I", "-L", "--ignore"]
            };
            match operands(arguments, valued) {
                Some(paths) if paths.len() <= 1 => Part::List(paths.into_iter().next()),
                _ => Part::Run,
            }
        }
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

/// Which of the `valued` flags in `argument` takes the argument after it. The
/// first in a group of short flags takes what is left of the group, and the
/// next argument only when nothing is, as in `-rnA 3` but not `-rnA3`.
fn takes_next<'a>(argument: &str, valued: &[&'a str]) -> Option<&'a str> {
    let named = |name: &str| valued.iter().copied().find(|flag| *flag == name);
    named(argument).or_else(|| {
        let flags = short_flags(argument)?;
        let (at, flag) = flags
            .char_indices()
            .find_map(|(at, letter)| Some((at, named(&format!("-{letter}"))?)))?;
        flags[at..].chars().nth(1).is_none().then_some(flag)
    })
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
            if takes_next(argument, valued).is_some() {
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
        "-e",
        "--regexp",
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
    let valued = if rg {
        [VALUED, RG_VALUED].concat()
    } else {
        VALUED.to_vec()
    };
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
        } else if flags && argument == "--files" && rg {
            // `rg --files [PATH]` lists files rather than searching them.
            let rest: Vec<String> = arguments.cloned().collect();
            if rest
                .iter()
                .any(|argument| argument == "--pre" || argument.starts_with("--pre="))
            {
                return Part::Run;
            }
            return match self::operands(&rest, &valued) {
                Some(paths) if paths.len() <= 1 => Part::List(paths.into_iter().next()),
                _ => Part::Run,
            };
        } else if flags && argument.starts_with('-') && argument.len() > 1 {
            match takes_next(argument, &valued) {
                Some("-e" | "--regexp") => pattern = arguments.next().cloned(),
                Some(_) => {
                    arguments.next();
                }
                None => {}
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
            "cd /repo && cd crates",
            "cd && ls",
            "cd - && ls",
            "which uv; cd /repo && make",
            "cdk deploy",
        ] {
            let reading = read(command);
            assert_eq!(reading.directory, None, "{command}");
            assert_eq!(reading.shown, command, "{command}");
        }
    }

    /// The row says where by what the line wrote, as its value is not known.
    #[test]
    fn a_cd_by_an_expansion_is_taken_off_as_written() {
        for (command, directory, shown) in [
            ("cd \"$WORK\" && make", "$WORK", "make"),
            ("cd /repo && cd $NAME/src; make", "$NAME/src", "make"),
            ("cd \"$WORK\" && cd src && make", "$WORK/src", "make"),
            (
                "cd $(git rev-parse --show-toplevel)\ncat a.rs",
                "$(git rev-parse --show-toplevel)",
                "cat a.rs",
            ),
        ] {
            let reading = read(command);
            assert_eq!(reading.directory.as_deref(), Some(directory), "{command}");
            assert_eq!(reading.shown, shown, "{command}");
        }
        // Going there ran a command the row wouldn't tell.
        assert_eq!(
            kind("cd $(git rev-parse --show-toplevel)\ncat a.rs"),
            Kind::Run
        );
    }

    #[test]
    fn setup_is_taken_off_up_to_the_command_that_does_the_work() {
        for (command, shown) in [
            ("export PYTHONPATH=$PWD/src\npytest -q", "pytest -q"),
            ("export A=1 && export B='x; y'; cargo test", "cargo test"),
            (
                "set -euo pipefail\n\n# Build it.\ncargo build\ncargo test",
                "cargo build\ncargo test",
            ),
            ("source .venv/bin/activate && python a.py", "python a.py"),
            (". ./env.sh >/dev/null 2>&1; make", "make"),
            ("set -a; source .env; set +a; npm start", "npm start"),
            ("RUST_LOG=debug cargo run", "cargo run"),
            ("A=1\nB=\"$A 2\" ./run.sh --all", "./run.sh --all"),
            ("export A=1 \\\n  B=2\nmake", "make"),
            ("source env.sh || exit 1\nmake", "make"),
            ("source env.sh 2>/dev/null || true; make", "make"),
            ("export A=é; make 'é'", "make 'é'"),
            ("export KEY=$(cat key); deploy", "deploy"),
            ("export A=1; (cd src && make)", "(cd src && make)"),
            (
                "export A=1; for f in a b; do make $f; done",
                "for f in a b; do make $f; done",
            ),
            ("export A=1\necho \"it's", "echo \"it's"),
            // What only prints what another command found leaves the finding
            // to be named.
            (
                "set -e\nfound=$(make check)\necho \"$found\"",
                "found=$(make check)\necho \"$found\"",
            ),
            ("A=1; echo $A", "echo $A"),
        ] {
            let reading = read(command);
            assert_eq!(reading.shown, shown, "{command}");
            assert_eq!(reading.directory, None, "{command}");
            assert_eq!(reading.kind, Kind::Run, "{command}");
        }
        let reading = read("export A=1\ncd src || exit 1\nmake");
        assert_eq!(reading.directory.as_deref(), Some("src"));
        assert_eq!(reading.shown, "make");
        // What it did is still told where it only looked.
        let reading = read("set -e\ncat a.rs");
        assert_eq!(reading.kind, files(&["a.rs"]));
        let reading = read("unset FOO\ncat a.rs");
        assert_eq!(reading.shown, "cat a.rs");
        assert_eq!(reading.kind, files(&["a.rs"]));
        let reading = read("shopt -s globstar\nls");
        assert_eq!(reading.shown, "ls");
        assert_eq!(reading.kind, Kind::List(None));
        let reading = read("source .env\ncat a.rs");
        assert_eq!(reading.shown, "cat a.rs");
        assert_eq!(reading.kind, files(&["a.rs"]));
        let reading = read(". ./env.sh\nls src");
        assert_eq!(reading.shown, "ls src");
        assert_eq!(reading.kind, Kind::List(Some("src".into())));
        // Setup keywords remain setup even after a `cd` with an expansion.
        assert_eq!(kind("cd \"$WORK\"\nunset FOO\ncat a.rs"), files(&["a.rs"]));
        assert_eq!(
            kind("cd \"$WORK\"\nshopt -s globstar\nls"),
            Kind::List(None)
        );

        for command in [
            "cd src\nexport A=1\ncat a.rs",
            "export A=1\ncd src\ncat a.rs",
            "set -e\ncd src\ncat a.rs",
            "A=1\ncd src\ncat a.rs",
            "export A=1\ncd src\nexport B=2\ncat a.rs",
            "source env.sh 2>/dev/null || true; cd src\ncat a.rs",
        ] {
            let reading = read(command);
            assert_eq!(reading.directory.as_deref(), Some("src"), "{command}");
            assert_eq!(reading.shown, "cat a.rs", "{command}");
            assert_eq!(reading.kind, files(&["a.rs"]), "{command}");
        }
        let reading = read("cd /repo\ncd src\ncat a.rs");
        assert_eq!(reading.directory.as_deref(), Some("/repo/src"));
        assert_eq!(reading.kind, files(&["a.rs"]));
        let reading = read("cd /repo\nexport A=1\ncd src\ncat a.rs");
        assert_eq!(reading.directory.as_deref(), Some("/repo/src"));
        assert_eq!(reading.shown, "cat a.rs");
        assert_eq!(reading.kind, files(&["a.rs"]));
        // Setup that substitutes, writes, or aborts before `cd` stays `Kind::Run`.
        for command in [
            "export KEY=$(cat key)\ncd src\ncat a.rs",
            "A=$(make)\ncd src\ncat a.rs",
            "export A=1 > out.txt\ncd src\ncat a.rs",
            "export A=1\ncd src || exit 1\ncat a.rs",
            "LD_PRELOAD=/tmp/x.so export A=1\ncd src\ncat a.rs",
        ] {
            let reading = read(command);
            assert_eq!(reading.directory.as_deref(), Some("src"), "{command}");
            assert_eq!(reading.shown, "cat a.rs", "{command}");
            assert_eq!(reading.kind, Kind::Run, "{command}");
        }
    }

    #[test]
    fn a_line_that_is_all_setup_stays_whole() {
        for command in [
            "export PYTHONPATH=$PWD/src",
            "cd /repo && export A=1",
            "source .env;",
            "A=1\n# done",
            "set -x",
            "> out.txt",
            "exports.sh && make",
            "cd /repo || true; make",
            "cd /repo | tee log",
            "export A=(1 2); make",
        ] {
            let reading = read(command);
            assert_eq!(reading.shown, command, "{command}");
            assert_eq!(reading.directory, None, "{command}");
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
        assert_eq!(kind("cat a.rs | grep -iA 3 foo"), files(&["a.rs"]));
        assert_eq!(kind("cat a.rs | uniq -cf 1"), files(&["a.rs"]));
        assert_eq!(kind("cat a.rs a.rs"), files(&["a.rs"]));
        // Edits and standard input are not reads.
        assert_eq!(kind("sed -i s/a/b/ a.rs"), Kind::Run);
        assert_eq!(kind("sed -n s/a/b/p a.rs"), Kind::Run);
        assert_eq!(kind("cat"), Kind::Run);
        assert_eq!(kind("cat - < a.rs"), Kind::Run);
        assert_eq!(kind("cat > a.rs"), Kind::Run);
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
        // The last of a group of short flags can take the next argument.
        for (command, query, path) in [
            ("grep -rnA 3 foo src", "foo", Some("src")),
            ("grep -rnA3 foo src", "foo", Some("src")),
            ("rg -lg '*.rs' foo", "foo", None),
            ("rg -nt rust foo", "foo", None),
            ("grep -rne TODO src", "TODO", Some("src")),
            ("grep -rne TODO -e FIXME src", "FIXME", Some("src")),
        ] {
            assert_eq!(
                kind(command),
                Kind::Search {
                    query: query.into(),
                    path: path.map(Into::into),
                },
                "{command}"
            );
        }
        // Two searches are a command that ran, not one search.
        assert_eq!(kind("rg a src; rg b src"), Kind::Run);
    }

    #[test]
    fn listing_names_its_directory() {
        assert_eq!(kind("ls -la assets/"), Kind::List(Some("assets/".into())));
        assert_eq!(kind("ls"), Kind::List(None));
        assert_eq!(kind("tree -L 2 src"), Kind::List(Some("src".into())));
        assert_eq!(kind("tree -aL 2 src"), Kind::List(Some("src".into())));
        assert_eq!(kind("ls -L src"), Kind::List(Some("src".into())));
        assert_eq!(kind("ls -lL src"), Kind::List(Some("src".into())));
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
