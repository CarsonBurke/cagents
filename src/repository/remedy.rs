//! What a person can do about a refusal that Git words for a terminal, where
//! it could ask or be tried again by hand.

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime},
};

use crate::process::{ProcessFailure, ProcessFailureKind};
#[cfg(any(feature = "ui", feature = "host"))]
use crate::{
    process::shell_quote,
    repository::{Oid, PushTarget, ValidatedBranchName, ValidationError},
};

/// A lock file at least this old is reported with its age so a person can tell
/// it is likely left behind rather than held by a command in flight.
const OLD_LOCK_AGE: Duration = Duration::from_secs(2 * 60 * 60);

const NOT_ALLOWED: &str = "The account Git signs in with can’t write to this project. If the project is yours, sign Git in again with an account or token that can write to it. If not, ask its owner for access, or push to a fork.";

/// What to do about `failure`, when Git's own words for it don't say or say
/// only for a terminal. `None` leaves them to speak.
///
/// A hook's output comes before Git's and may quote any of these, so only
/// what stands where Git itself ends with it counts.
pub fn git_remedy(failure: &ProcessFailure) -> Option<String> {
    if failure.kind != ProcessFailureKind::Exit {
        return None;
    }
    let lines = failure.output_lines();
    let verdict = || lines.iter().rev().take_while(|line| is_verdict(line));
    locked(&lines)
        .or_else(|| verdict().find_map(|line| unidentified(line)))
        .or_else(|| verdict().find_map(|line| unauthorized(line)))
        .or_else(|| verdict().find_map(|line| refused_access(line, &lines)))
        .or_else(|| unreachable(&lines))
        .or_else(|| {
            verdict()
                .any(|line| line == "fatal: failed to write commit object")
                .then(|| unsigned(&lines))
                .flatten()
        })
}

fn is_verdict(line: &str) -> bool {
    line.starts_with("fatal: ") || line.starts_with("error: ")
}

/// A lock file that was there already: another command's, or left behind.
fn locked(lines: &[String]) -> Option<String> {
    locked_at(lines, SystemTime::now())
}

fn locked_at(lines: &[String], now: SystemTime) -> Option<String> {
    let lock = lines
        .iter()
        .rev()
        .take_while(|line| is_verdict(line) || follows_lock(line))
        .find_map(|line| lock_file(line))?;
    Some(match old_lock_age(&lock, now) {
        Some(age) => format!(
            "Git lock {lock} is {age}. Check whether another Git command or commit editor is \
             still running in this repository; if nothing is, delete {lock}, then try again."
        ),
        None => format!(
            "Another Git command is at work in this repository. Try again in a moment. If nothing \
             is running, one that crashed left its lock behind: delete {lock}, then try again."
        ),
    })
}

/// How old `lock` is when it is an existing regular file at an absolute path
/// that is at least [`OLD_LOCK_AGE`] old.
fn old_lock_age(lock: &str, now: SystemTime) -> Option<String> {
    if crate::device::is_remote() {
        return None;
    }
    let path = Path::new(lock);
    if !path.is_absolute() {
        return None;
    }
    let metadata = fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let elapsed = now.duration_since(modified).ok()?;
    format_old_lock_age(elapsed)
}

fn format_old_lock_age(elapsed: Duration) -> Option<String> {
    if elapsed < OLD_LOCK_AGE {
        return None;
    }
    let hours = elapsed.as_secs() / 3_600;
    if hours < 24 {
        Some(format!("about {hours} hours old"))
    } else {
        let days = hours / 24;
        if days == 1 {
            Some("about 1 day old".to_owned())
        } else {
            Some(format!("about {days} days old"))
        }
    }
}

/// Whether Git prints `line` after saying what is locked: its advice, which
/// ran to five lines before Git 2.54, or its table of the refs a fetch or push
/// went over.
fn follows_lock(line: &str) -> bool {
    if line.contains(" -> ") && line.starts_with(' ') {
        return true;
    }
    [
        "Another git process seems to be running in this repository",
        "Lock may be held by process ",
        "Lock was held by process ",
        "From ",
        "To ",
        "! ",
    ]
    .iter()
    .any(|start| line.starts_with(start))
        || [
            "an editor opened by 'git commit'. Please make sure all processes",
            "are terminated then try again. If it still fails, a git process",
            "may have crashed in this repository earlier:",
            "remove the file manually to continue.",
        ]
        .contains(&line)
}

fn lock_file(line: &str) -> Option<String> {
    let said = line.strip_suffix('.').unwrap_or(line);
    let taken = said.strip_suffix(": File exists")?;
    let lock = if let Some((_, path)) = taken.split_once("Unable to create '") {
        path.strip_suffix('\'')?.to_owned()
    } else {
        let (_, file) = taken.split_once("could not lock config file ")?;
        format!("{file}.lock")
    };
    lock.ends_with(".lock").then_some(lock)
}

fn unidentified(line: &str) -> Option<String> {
    line.contains("auto-detect").then(|| {
        format!(
            "Git doesn’t know whose name to put on commits. In {}, run git config --global user.name \"Your Name\" and git config --global user.email you@example.com with your own, then try again.",
            crate::device::a_terminal()
        )
    })
}

fn unauthorized(line: &str) -> Option<String> {
    let asked = line
        .strip_prefix("fatal: could not read Username for '")
        .or_else(|| line.strip_prefix("fatal: could not read Password for '"))?;
    let (address, _) = asked.split_once("': ")?;
    let how = if is_github(address) {
        sign_git_in()
    } else {
        format!(
            "Save one with a Git credential helper on {}",
            crate::device::computer()
        )
    };
    Some(format!(
        "Git has no saved sign-in for {address}, and can’t ask for one here. {how}, then try again."
    ))
}

fn sign_git_in() -> String {
    format!(
        "In {}, run gh auth login and let it sign Git in",
        crate::device::a_terminal()
    )
}

fn is_github(address: &str) -> bool {
    let rest = address.split_once("://").map_or(address, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or(rest);
    host.rsplit('@').next() == Some("github.com")
}

/// What an HTTPS remote, or the way to it, turned down.
fn refused_access(line: &str, lines: &[String]) -> Option<String> {
    if let Some(rest) = line.strip_prefix("fatal: Authentication failed for '") {
        let address = rest.strip_suffix('\'')?;
        let how = if is_github(address) {
            sign_git_in()
        } else {
            format!(
                "Save a new one with the Git credential helper on {}",
                crate::device::computer()
            )
        };
        return Some(format!(
            "{address} didn’t accept the sign-in Git has saved. {how}, then try again."
        ));
    }
    let (_, why) = line
        .strip_prefix("fatal: unable to access '")?
        .split_once("': ")?;
    if why == "The requested URL returned error: 403" {
        // An archived project, single sign-on and others end in a 403 too, and
        // say so in the remote's own words.
        return lines
            .iter()
            .any(|line| line.strip_prefix("remote: ").is_some_and(denies_permission))
            .then(|| NOT_ALLOWED.to_owned());
    }
    why.strip_prefix("Could not resolve host: ").map(offline)
}

/// Whether the remote says that the account signed in lacks the right.
fn denies_permission(said: &str) -> bool {
    said.starts_with("Permission to ") && said.contains(" denied to ")
}

fn offline(host: &str) -> String {
    format!(
        "Git couldn’t find {host}. Check the internet connection of the computer the project is on, then try again."
    )
}

/// What SSH said right before Git gave up on it.
fn unreachable(lines: &[String]) -> Option<String> {
    let said = lines.windows(2).rev().find_map(|pair| {
        (pair[1] == "fatal: Could not read from remote repository.").then_some(&pair[0])
    })?;
    if said.contains("Permission denied (publickey") {
        return Some(format!(
            "The remote didn’t accept an SSH key from {}. If yours has a passphrase, unlock it with ssh-add in {}; otherwise add a key to your account on the remote. Then try again.",
            crate::device::computer(),
            crate::device::a_terminal()
        ));
    }
    if said.strip_prefix("ERROR: ").is_some_and(denies_permission) {
        return Some(NOT_ALLOWED.to_owned());
    }
    if let Some((host, _)) = said
        .strip_prefix("ssh: Could not resolve hostname ")
        .and_then(|rest| rest.split_once(": "))
    {
        return Some(offline(host));
    }
    if said != "Host key verification failed." {
        return None;
    }
    let changed = lines
        .iter()
        .any(|line| line.contains("REMOTE HOST IDENTIFICATION HAS CHANGED"));
    let terminal = crate::device::a_terminal();
    Some(if changed {
        format!(
            "The remote’s host key isn’t the one SSH knows, so it refused to connect. Check with whoever runs the remote that the key was changed on purpose, then remove the old one with ssh-keygen -R and its host name in {terminal}."
        )
    } else {
        format!(
            "SSH doesn’t know the remote’s host key yet. Connect to it once with ssh in {terminal} to check and accept the key, then try again."
        )
    })
}

fn unsigned(lines: &[String]) -> Option<String> {
    let signing = lines
        .iter()
        .rposition(|line| line.contains("gpg failed to sign the data"))?;
    let why = lines[signing..]
        .iter()
        .find_map(|line| line.strip_prefix("gpg: signing failed: "))
        .map(|why| format!(" ({why})"))
        .unwrap_or_default();
    Some(format!(
        "Git couldn’t sign the commit{why}. Sign something with the key in {}, to unlock it or see what’s wrong with it, then try again.",
        crate::device::a_terminal()
    ))
}

/// The command, to paste into a terminal, that replaces `seen`, the commit
/// `target` was shown to have, with `branch`. Git refuses it where the remote
/// has another by then, whatever was fetched meanwhile.
///
/// It names the remote and both branches: without them `push.default` or
/// `remote.<name>.push` chooses, which can force every branch there is, and a
/// branch named alone can still be sent to another name.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn force_push_command(
    branch: &ValidatedBranchName,
    target: &PushTarget,
    seen: &Oid,
) -> Result<String, ValidationError> {
    let there = target.remote_side_ref()?;
    let there = there.as_str();
    let to = there.strip_prefix("refs/heads/").unwrap_or(there);
    let seen = abbreviated(seen);
    // Git reads a leading + as an unconditional force, not as part of a name.
    let from = if branch.as_str().starts_with('+') {
        branch.full_ref()
    } else {
        branch.as_str().to_owned()
    };
    Ok(format!(
        "git push {} {} {}",
        shell_quote(&format!("--force-with-lease={to}:{seen}")),
        shell_quote(target.remote()),
        shell_quote(&format!("{from}:{to}"))
    ))
}

/// The command, to paste into a terminal, that brings copies of `commits` to
/// `branch` and then does [`force_push_command`].
///
/// It is one command so that what Git refuses to copy, over a conflict or an
/// uncommitted change, isn't deleted by the push. `-x` notes in each copy what
/// it is of, which still tells once a conflict made the two differ. A checkout
/// that isn't on `branch` goes to it, or stops where another has it.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn bring_over_command(
    branch: &ValidatedBranchName,
    commits: &[Oid],
    target: &PushTarget,
    seen: &Oid,
) -> Result<String, ValidationError> {
    let push = force_push_command(branch, target, seen)?;
    let commits = commits.iter().map(abbreviated).collect::<Vec<_>>();
    Ok(format!(
        "git switch {} && git cherry-pick -x {} && {push}",
        shell_quote(branch.as_str()),
        commits.join(" ")
    ))
}

/// The command, to paste into a terminal, that lists what `seen`, the commit
/// shown for the upstream, has and `branch` lacks. It ends at that commit
/// rather than at the upstream, which a fetch moves, and leaves out no
/// copies: Git takes commits that differ in white space for those.
#[cfg(any(feature = "ui", feature = "host"))]
pub fn upstream_log_command(branch: &ValidatedBranchName, seen: &Oid) -> String {
    let range = format!("{}..{}", branch.as_str(), abbreviated(seen));
    format!("git log {}", shell_quote(&range))
}

/// Long enough to name one commit in any repository.
#[cfg(any(feature = "ui", feature = "host"))]
fn abbreviated(commit: &Oid) -> &str {
    &commit.as_str()[..12]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_push_waits_for_the_commits_to_bring_over() {
        let oid = |digit: &str| Oid::parse(digit.repeat(40)).unwrap();
        let named = |branch: &str| ValidatedBranchName::parse(branch).unwrap();
        let bring = |branch: &str, commits: &[Oid]| {
            let target = PushTarget::SetUpstream {
                remote: "origin".into(),
                remote_branch: named(branch),
            };
            bring_over_command(&named(branch), commits, &target, &oid("a")).unwrap()
        };
        assert_eq!(
            bring("topic", &[oid("1"), oid("2")]),
            "git switch topic && git cherry-pick -x 111111111111 222222222222 && \
             git push --force-with-lease=topic:aaaaaaaaaaaa origin topic:topic"
        );
        assert_eq!(
            bring("a;id", &[oid("1")]),
            "git switch 'a;id' && git cherry-pick -x 111111111111 && \
             git push '--force-with-lease=a;id:aaaaaaaaaaaa' origin 'a;id:a;id'"
        );
        assert_eq!(
            upstream_log_command(&named("topic"), &oid("a")),
            "git log topic..aaaaaaaaaaaa"
        );
        assert_eq!(
            upstream_log_command(&named("a;id"), &oid("a")),
            "git log 'a;id..aaaaaaaaaaaa'"
        );
    }

    #[cfg(any(feature = "ui", feature = "host"))]
    #[test]
    fn a_force_push_names_the_one_branch_it_replaces() {
        use crate::repository::ValidatedRefName;

        let command = |remote: &str, branch: &str, there: &str| {
            let target = PushTarget::Upstream {
                remote: remote.into(),
                remote_ref: ValidatedRefName::parse(format!("refs/remotes/{remote}/{there}"))
                    .unwrap(),
            };
            force_push_command(
                &ValidatedBranchName::parse(branch).unwrap(),
                &target,
                &Oid::parse("0123456789abcdef".repeat(4)).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            command("origin", "topic", "topic"),
            "git push --force-with-lease=topic:0123456789ab origin topic:topic"
        );
        assert_eq!(
            command("te/am", "mine", "work/topic"),
            "git push --force-with-lease=work/topic:0123456789ab te/am mine:work/topic"
        );
        // Git accepts these names, and this is pasted into a shell.
        assert_eq!(
            command("origin", "a;id", "a;id"),
            "git push '--force-with-lease=a;id:0123456789ab' origin 'a;id:a;id'"
        );
        assert_eq!(
            command("o$r", "it's", "$(id)"),
            r"git push '--force-with-lease=$(id):0123456789ab' 'o$r' 'it'\''s:$(id)'"
        );
        assert_eq!(
            command("origin", "+p", "+p"),
            "git push --force-with-lease=+p:0123456789ab origin refs/heads/+p:+p"
        );
    }

    fn failure(kind: ProcessFailureKind, said: &str) -> ProcessFailure {
        ProcessFailure {
            kind,
            program: "git".into(),
            exit_code: Some(128),
            signal: None,
            stdout: Vec::new(),
            stderr: said.into(),
            message: String::new(),
            started: true,
        }
    }

    fn remedy(said: &str) -> Option<String> {
        git_remedy(&failure(ProcessFailureKind::Exit, said))
    }

    #[test]
    fn a_lock_left_behind_is_named() {
        for (said, lock) in [
            (
                "fatal: Unable to create '/srv/demo/.git/index.lock': File exists.\n\n\
                 Another git process seems to be running in this repository, or the lock file may be stale",
                "/srv/demo/.git/index.lock",
            ),
            (
                "fatal: Unable to create '/srv/demo/.git/index.lock': File exists.\n\n\
                 Another git process seems to be running in this repository, e.g.\n\
                 an editor opened by 'git commit'. Please make sure all processes\n\
                 are terminated then try again. If it still fails, a git process\n\
                 may have crashed in this repository earlier:\n\
                 remove the file manually to continue.",
                "/srv/demo/.git/index.lock",
            ),
            (
                "error: cannot lock ref 'refs/remotes/origin/main': Unable to create \
                 '/srv/demo/.git/refs/remotes/origin/main.lock': File exists.\n\n\
                 Another git process seems to be running in this repository, or the lock file may be stale\n\
                 From /srv/demo\n \
                 ! a704f72..5a5c091  main       -> origin/main  (unable to update local ref)",
                "/srv/demo/.git/refs/remotes/origin/main.lock",
            ),
            (
                "error: cannot lock ref 'refs/remotes/origin/main': Unable to create \
                 '/srv/demo/.git/refs/remotes/origin/main.lock': File exists.\n\
                 From /srv/demo\n \
                 ! b930408..8f0f455  main       -> origin/main  (unable to update local ref)\n   \
                 b930408..8f0f455  other      -> origin/other\n \
                 * [new branch]      zed        -> origin/zed",
                "/srv/demo/.git/refs/remotes/origin/main.lock",
            ),
            (
                "error: could not lock config file .git/config: File exists\n\
                 error: unable to write upstream branch configuration",
                ".git/config.lock",
            ),
            (
                "error: update_ref failed for ref 'refs/heads/main': cannot lock ref 'refs/heads/main': \
                 Unable to create '/srv/demo/.git/refs/heads/main.lock': File exists.",
                "/srv/demo/.git/refs/heads/main.lock",
            ),
        ] {
            let remedy = remedy(said).expect(said);
            assert!(remedy.contains(&format!("delete {lock}, ")), "{remedy}");
        }
        for said in [
            // The remote's files can't be deleted here.
            "remote: fatal: Unable to create '/srv/x.git/shallow.lock': File exists.",
            "fatal: Unable to create '/srv/demo/.git/index.lock': Permission denied",
            "error: 'notes': File exists",
        ] {
            assert_eq!(remedy(said), None, "{said}");
        }
    }

    #[test]
    fn what_git_would_ask_a_terminal_for_is_said() {
        for (said, expected) in [
            (
                "Author identity unknown\n\n*** Please tell me who you are.\n\nRun\n\n\
                 fatal: unable to auto-detect email address (got 'dev@host.(none)')",
                "whose name",
            ),
            (
                "fatal: could not read Username for 'https://git.example.com': terminal prompts disabled",
                "sign-in for https://git.example.com, and can’t ask for one here. Save one",
            ),
            (
                "fatal: could not read Password for 'https://dev@github.com': terminal prompts disabled",
                "gh auth login",
            ),
            (
                "git@git.example.com: Permission denied (publickey).\n\
                 fatal: Could not read from remote repository.\n\n\
                 Please make sure you have the correct access rights\nand the repository exists.",
                "ssh-add",
            ),
            (
                "Host key verification failed.\nfatal: Could not read from remote repository.",
                "accept the key",
            ),
            (
                "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @\n\
                 Host key verification failed.\nfatal: Could not read from remote repository.",
                "ssh-keygen -R",
            ),
            (
                "error: gpg failed to sign the data:\n[GNUPG:] KEY_CONSIDERED 0 0\n\
                 gpg: signing failed: No pinentry\n\nfatal: failed to write commit object",
                "sign the commit (No pinentry).",
            ),
            (
                "remote: Permission to octo/app.git denied to dev.\n\
                 fatal: unable to access 'https://github.com/octo/app.git/': The requested URL returned error: 403",
                "push to a fork",
            ),
            (
                "ERROR: Permission to octo/app.git denied to dev.\n\
                 fatal: Could not read from remote repository.\n\n\
                 Please make sure you have the correct access rights\nand the repository exists.",
                "push to a fork",
            ),
            (
                "remote: Invalid username or token.\n\
                 fatal: Authentication failed for 'https://github.com/octo/app.git/'",
                "gh auth login",
            ),
            (
                "fatal: Authentication failed for 'https://git.example.com/github.com/app.git/'",
                "Save a new one",
            ),
            (
                "fatal: unable to access 'https://github.com/octo/app.git/': Could not resolve host: github.com",
                "couldn’t find github.com. Check the internet",
            ),
            (
                "ssh: Could not resolve hostname github.com: Name or service not known\n\
                 fatal: Could not read from remote repository.",
                "couldn’t find github.com. Check the internet",
            ),
        ] {
            let remedy = remedy(said).expect(said);
            assert!(remedy.contains(expected), "{remedy}");
        }
    }

    #[test]
    fn a_403_for_another_reason_keeps_the_remotes_words() {
        let refused = "fatal: unable to access 'https://github.com/octo/app.git/': The requested URL returned error: 403";
        assert_eq!(remedy(refused), None);
        for said in [
            "This repository was archived so it is read-only.",
            "Write access to repository not granted.",
        ] {
            assert_eq!(remedy(&format!("remote: {said}\n{refused}")), None);
        }
    }

    #[test]
    fn what_a_hook_quotes_is_not_gits_verdict() {
        for quoted in [
            "fatal: Unable to create '/tmp/case/.git/index.lock': File exists.\n\n\
             Another git process seems to be running in this repository",
            "fatal: Unable to create '/tmp/case/.git/index.lock': File exists.\n\n\
             Another git process seems to be running in this repository, e.g.\n\
             remove the file manually to continue.",
            "fatal: unable to auto-detect email address (got 'ci@host.(none)')",
            "fatal: could not read Username for 'https://git.example.com': terminal prompts disabled",
            "Host key verification failed.",
            "remote: Permission to octo/app.git denied to dev.\n\
             fatal: unable to access 'https://github.com/octo/app.git/': The requested URL returned error: 403",
        ] {
            let said = format!("{quoted}\n2 tests failed");
            assert_eq!(remedy(&said), None, "{said}");
        }
        assert_eq!(
            git_remedy(&failure(
                ProcessFailureKind::TimedOut,
                "Host key verification failed.\nfatal: Could not read from remote repository."
            )),
            None
        );
    }

    #[test]
    fn hours_old_lock_names_file_age_and_what_to_check() {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("index.lock");
        let file = fs::File::create(&old).unwrap();
        let now = SystemTime::now();
        file.set_modified(now - Duration::from_secs(6 * 3_600 + 60))
            .unwrap();
        let said = format!(
            "fatal: Unable to create '{}': File exists.\n\n\
             Another git process seems to be running in this repository",
            old.display()
        );
        let text = remedy(&said).expect("hours-old lock remedy");
        assert!(text.contains(&old.display().to_string()), "{text}");
        assert!(text.contains("about 6 hours old"), "{text}");
        assert!(text.contains("Check whether another Git command"), "{text}");
        assert!(
            text.contains(&format!("delete {}, ", old.display())),
            "{text}"
        );

        // A fresh lock must not falsely claim to be hours old.
        let fresh = directory.path().join("config.lock");
        fs::File::create(&fresh).unwrap();
        let fresh_text = remedy(&format!(
            "fatal: Unable to create '{}': File exists.",
            fresh.display()
        ))
        .expect("fresh lock remedy");
        assert!(
            fresh_text.starts_with("Another Git command is at work in this repository."),
            "{fresh_text}"
        );
        assert!(!fresh_text.contains("hours old"), "{fresh_text}");

        // A future modification time fails closed to the ordinary message.
        let future = directory.path().join("packed-refs.lock");
        fs::File::create(&future)
            .unwrap()
            .set_modified(now + Duration::from_secs(3_600))
            .unwrap();
        let future_text = remedy(&format!(
            "fatal: Unable to create '{}': File exists.",
            future.display()
        ))
        .expect("future lock remedy");
        assert!(
            future_text.starts_with("Another Git command is at work in this repository."),
            "{future_text}"
        );

        // A symlink is not followed when checking lock age.
        let link = directory.path().join("HEAD.lock");
        std::os::unix::fs::symlink(&old, &link).unwrap();
        let link_text = remedy(&format!(
            "fatal: Unable to create '{}': File exists.",
            link.display()
        ))
        .expect("symlink lock remedy");
        assert!(
            link_text.starts_with("Another Git command is at work in this repository."),
            "{link_text}"
        );
    }

    #[test]
    fn old_lock_age_formats_hours_and_days_at_boundaries() {
        assert_eq!(
            format_old_lock_age(Duration::from_secs(2 * 3_600 - 1)),
            None
        );
        assert_eq!(
            format_old_lock_age(Duration::from_secs(2 * 3_600)),
            Some("about 2 hours old".to_owned())
        );
        assert_eq!(
            format_old_lock_age(Duration::from_secs(23 * 3_600 + 3_599)),
            Some("about 23 hours old".to_owned())
        );
        assert_eq!(
            format_old_lock_age(Duration::from_secs(24 * 3_600)),
            Some("about 1 day old".to_owned())
        );
        assert_eq!(
            format_old_lock_age(Duration::from_secs(47 * 3_600)),
            Some("about 1 day old".to_owned())
        );
        assert_eq!(
            format_old_lock_age(Duration::from_secs(48 * 3_600)),
            Some("about 2 days old".to_owned())
        );
    }
}
