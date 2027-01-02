//! What runs in a terminal, by name, for a question whose answer stops it.
//!
//! A command line can hold a secret, so none is shown. A program is named by
//! its file, and one known to take a subcommand or the name of a script by
//! that as well, such as `npm run dev`.

use crate::model::TerminalId;
use serde::{Deserialize, Serialize};

/// A terminal, and the name of each program running in it: what is in front
/// of it first. None where nothing could be named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Running {
    pub terminal: TerminalId,
    pub programs: Vec<String>,
}

/// As many programs as are named before the rest are only counted.
const NAMED: usize = 3;
const LONGEST_WORD: usize = 40;
/// Shorter than the access tokens of common services.
const LONGEST_SUBJECT: usize = 30;

/// What follows a runner's subcommand in its name.
enum Then {
    Nothing,
    /// The name of a script or task, after one of these.
    Script(&'static [&'static str]),
}

/// How a program that runs others by name is told apart from another of the
/// same program. `None` for any other program.
fn runner(program: &str) -> Option<Then> {
    Some(match program {
        "npm" | "pnpm" | "yarn" | "bun" => Then::Script(&["run", "run-script", "exec", "dlx", "x"]),
        "uv" | "poetry" | "pipenv" | "mise" | "hatch" | "pdm" => Then::Script(&["run"]),
        "deno" => Then::Script(&["task"]),
        "docker" | "podman" => Then::Script(&["compose"]),
        "npx" | "bunx" | "uvx" | "cargo" | "go" | "git" | "make" | "gmake" | "just" | "task"
        | "rake" | "rails" | "bundle" | "gradle" | "gradlew" | "mvn" | "mvnw" | "dotnet"
        | "terraform" | "kubectl" | "helm" | "brew" | "flutter" | "gh" | "systemctl" | "apt"
        | "pacman" | "dnf" => Then::Nothing,
        _ => return None,
    })
}

/// A word that names something and can hardly be anything else.
fn plain(word: &str) -> bool {
    word.len() <= LONGEST_SUBJECT
        && word.starts_with(|first: char| first.is_ascii_alphanumeric())
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The file in `path`, where that is all there can be to it.
fn script(path: &str) -> Option<&str> {
    // One handed over as an open file, as `bash <(...)` does, has no name.
    let nameless = ["-", "/dev/", "/proc/"];
    Some(file_name(path))
        .filter(|name| !nameless.iter().any(|start| path.starts_with(start)) && plain(name))
}

/// Whether `program` only runs the script it is given.
pub fn interpreter(program: &str) -> bool {
    let name = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    matches!(
        name,
        "node" | "nodejs" | "python" | "pypy" | "ruby" | "perl" | "php" | "lua"
    )
}

/// Whether `program` is a shell, each that
/// [`is_interactive_shell`](crate::model::LaunchRecipe::is_interactive_shell)
/// knows among them.
pub fn shell(program: &str) -> bool {
    matches!(
        program,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "ksh93"
            | "mksh"
            | "pdksh"
            | "yash"
            | "csh"
            | "tcsh"
            | "nu"
            | "xonsh"
            | "elvish"
            | "pwsh"
    )
}

/// The name of the program that runs as `arguments`, its own name first.
/// `executable` is the name of the file it runs from and `known_as` what the
/// system calls it, where they can be read. `None` when nothing names it.
pub fn name(arguments: &[String], executable: Option<&str>, known_as: &str) -> Option<String> {
    let first = arguments.first().map_or("", |first| first.trim());
    let (program, rest) =
        if first.contains(char::is_whitespace) && executable != Some(file_name(first)) {
            // A program that renames itself, as npm does, writes one line there.
            let mut words = first.split_whitespace().map(str::to_owned);
            let program = words.next().unwrap_or_default();
            (program, words.collect())
        } else {
            (first.to_owned(), arguments.get(1..).unwrap_or(&[]).to_vec())
        };
    // A login shell's starts with a dash.
    let program = file_name(program.trim_start_matches('-'));
    let program = if program.is_empty() {
        // Renamed by the program too, maybe.
        known_as.split_whitespace().next().map(file_name)?
    } else {
        program
    };
    let program: String = program
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}'))
        .take(LONGEST_WORD)
        .collect();
    let program = program.trim_end_matches(':');
    (!program.is_empty()).then(|| with_subject(program, &rest))
}

/// `program`, with what it runs where that can be told from `rest`.
fn with_subject(program: &str, rest: &[String]) -> String {
    let next = rest.first().map(String::as_str);
    if interpreter(program) {
        if let (Some("-m"), Some(module)) = (next, rest.get(1)) {
            return match plain(module) {
                true => format!("{program} -m {module}"),
                false => program.to_owned(),
            };
        }
        let Some(path) = next.filter(|path| script(path).is_some()) else {
            return program.to_owned();
        };
        let file = file_name(path);
        // A package's own launcher is the program the person started.
        let launched = match file {
            "npm-cli.js" => "npm",
            "npx-cli.js" => "npx",
            "pnpm.cjs" | "pnpm.js" => "pnpm",
            "yarn.js" | "yarn.cjs" => "yarn",
            installed if path.contains("/bin/") || path.contains("/.bin/") => installed,
            _ => return format!("{program} {file}"),
        };
        return with_subject(launched, &rest[1..]);
    }
    if shell(program) {
        return match next.and_then(script) {
            // A runner that is itself a shell script, as `gradlew` is.
            Some(file) if runner(file).is_some() => with_subject(file, &rest[1..]),
            Some(file) => format!("{program} {file}"),
            None => program.to_owned(),
        };
    }
    let Some(then) = runner(program) else {
        return program.to_owned();
    };
    let mut words = rest.iter().map(String::as_str).peekable();
    // Which toolchain cargo runs with.
    words.next_if(|word| program == "cargo" && word.starts_with('+'));
    // What follows an option may be its value, which may be anything.
    let Some(subcommand) = words.next().filter(|word| plain(word)) else {
        return program.to_owned();
    };
    let named = match then {
        Then::Script(before) if before.contains(&subcommand) => {
            words.next().filter(|word| plain(word))
        }
        _ => None,
    };
    match named {
        Some(named) => format!("{program} {subcommand} {named}"),
        None => format!("{program} {subcommand}"),
    }
}

/// What a program is called that runs, but whose name can't be read.
pub const UNNAMED: &str = "a program";

/// `programs` in a row, as a sentence has them: "npm run dev and vim". Those
/// of the same name are counted. `None` when there are none.
pub fn listed<S: AsRef<str>>(programs: &[S]) -> Option<String> {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for program in programs {
        let program = program.as_ref();
        match counted.iter_mut().find(|(name, _)| *name == program) {
            Some((_, count)) => *count += 1,
            None => counted.push((program, 1)),
        }
    }
    // It says least, so it comes last.
    counted.sort_by_key(|(name, _)| *name == UNNAMED);
    let mut names: Vec<String> = (counted.iter().take(NAMED))
        .map(|(name, count)| match count {
            1 => (*name).to_owned(),
            count if *name == UNNAMED => format!("{count} programs"),
            count => format!("{count} × {name}"),
        })
        .collect();
    let more: usize = counted.iter().skip(NAMED).map(|(_, count)| count).sum();
    if more > 0 {
        names.push(format!("{more} more"));
    }
    let last = names.pop()?;
    Some(match names.as_slice() {
        // A sentence begins with it.
        [] if last == UNNAMED => "A program".into(),
        [] => last,
        [one] => format!("{one} and {last}"),
        several => format!("{}, and {last}", several.join(", ")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(line: &[&str]) -> Option<String> {
        let arguments: Vec<String> = line.iter().map(|word| (*word).to_owned()).collect();
        name(&arguments, None, "known")
    }

    #[test]
    fn a_runner_is_named_with_what_it_runs() {
        for (line, name) in [
            // npm rewrites its command line into one word.
            (&["npm run dev"][..], "npm run dev"),
            (&["npm run dev --token=s3cret"], "npm run dev"),
            (
                &[
                    "node",
                    "/usr/lib/node_modules/npm/bin/npm-cli.js",
                    "run",
                    "dev",
                ],
                "npm run dev",
            ),
            (&["pnpm", "dev"], "pnpm dev"),
            (&["cargo", "+nightly", "test", "--", "one"], "cargo test"),
            (&["/usr/bin/docker", "compose", "up"], "docker compose up"),
            (&["uv", "run", "serve.py"], "uv run serve.py"),
            (&["node", "/app/node_modules/.bin/vite", "--host"], "vite"),
            (&["node", "server.js", "s3cret"], "node server.js"),
            (
                &["python3.12", "-m", "http.server", "80"],
                "python3.12 -m http.server",
            ),
            (&["bash", "/home/ann/deploy.sh", "s3cret"], "bash deploy.sh"),
            (&["/bin/sh", "./gradlew", "build"], "gradlew build"),
            (&["-fish"], "fish"),
            (&["bash", "/dev/fd/63"], "bash"),
            (&["nginx: master process /usr/sbin/nginx"], "nginx"),
            (&[""], "known"),
            (&[], "known"),
        ] {
            assert_eq!(named(line).as_deref(), Some(name), "{line:?}");
        }
    }

    /// A command line may hold a secret wherever a name isn't certain.
    #[test]
    fn nothing_that_may_be_a_secret_is_named() {
        for line in [
            &["mysql", "-ps3cret", "s3cret"][..],
            &["curl", "-H", "Authorization: s3cret"],
            &["/usr/bin/psql postgres://ann:s3cret@host/db"],
            &["npm", "--token", "s3cret", "run", "dev"],
            &["npm", "run", "TOKEN=s3cret"],
            &["make", "TOKEN=s3cret", "deploy"],
            &["cargo", "--config", "s3cret", "run"],
            &["git", "https://ann:s3cret@host/repo"],
            &["python", "-c", "s3cret"],
            &["node", "-e", "s3cret"],
            &["bash", "-c", "s3cret"],
            &["ssh", "s3cret@host"],
            &["npm", "s3cret-abcdefghijklmnopqrstuvwxyz"],
        ] {
            let name = named(line).unwrap();
            assert!(!name.contains("s3cret"), "{name}");
            assert!(!name.contains(' ') || name == "npm run", "{name}");
        }
    }

    #[test]
    fn a_folder_with_a_space_is_not_taken_for_a_program() {
        let line = ["/opt/My App/run me".to_owned()];
        assert_eq!(name(&line, Some("run me"), "").as_deref(), Some("run me"));
        assert_eq!(name(&line, None, "").as_deref(), Some("My"));
    }

    #[test]
    fn programs_are_listed_as_a_sentence_has_them() {
        let list = |programs: &[&str]| listed(programs);
        assert_eq!(list(&[]), None);
        assert_eq!(list(&["vim"]).as_deref(), Some("vim"));
        assert_eq!(list(&[UNNAMED]).as_deref(), Some("A program"));
        assert_eq!(
            list(&[UNNAMED, "vim", UNNAMED]).as_deref(),
            Some("vim and 2 programs")
        );
        assert_eq!(
            list(&["npm run dev", "vim"]).as_deref(),
            Some("npm run dev and vim")
        );
        assert_eq!(
            list(&["a", "b", "a", "c", "d", "e"]).as_deref(),
            Some("2 × a, b, c, and 2 more")
        );
    }
}
