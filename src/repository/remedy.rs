//! What a person can do about a refusal that Git words for a terminal, where
//! it could ask or be tried again by hand.

/// What to do about the failure that printed `lines`, when Git's own words
/// for it don't say or say only for a terminal. `None` leaves them to speak.
pub fn git_remedy(lines: &[String]) -> Option<String> {
    // What the remote's own Git said is about files that are not here.
    let mut lines = lines
        .iter()
        .map(String::as_str)
        .filter(|line| !line.starts_with("remote:"));
    lines
        .clone()
        .find_map(locked)
        .or_else(|| lines.clone().find_map(unidentified))
        .or_else(|| lines.clone().find_map(unauthorized))
        .or_else(|| {
            lines
                .any(|line| line.contains("gpg failed to sign the data"))
                .then(|| unsigned(lines))
        })
}

/// A lock file that was there already: another command's, or left behind.
fn locked(line: &str) -> Option<String> {
    let said = line.strip_suffix('.').unwrap_or(line);
    let taken = said.strip_suffix(": File exists")?;
    let lock = if let Some((_, path)) = taken.split_once("Unable to create '") {
        path.strip_suffix('\'')?.to_owned()
    } else {
        let (_, file) = taken.split_once("could not lock config file ")?;
        format!("{file}.lock")
    };
    if !lock.ends_with(".lock") {
        return None;
    }
    Some(format!(
        "Another Git command is at work in this repository. Try again in a moment. If nothing is running, one that crashed left its lock behind: delete {lock}, then try again."
    ))
}

fn unidentified(line: &str) -> Option<String> {
    [
        "Please tell me who you are",
        "fatal: empty ident name",
        "fatal: unable to auto-detect email address",
    ]
    .iter()
    .any(|said| line.contains(said))
    .then(|| {
        "Git doesn’t know whose name to put on commits. In a terminal, set it with “git config --global user.name” and “git config --global user.email”, then try again.".to_owned()
    })
}

fn unauthorized(line: &str) -> Option<String> {
    if let Some(asked) = line
        .strip_prefix("fatal: could not read Username for '")
        .or_else(|| line.strip_prefix("fatal: could not read Password for '"))
    {
        let (address, _) = asked.split_once("': ")?;
        return Some(format!(
            "Git has no saved sign-in for {address}, and can’t ask for one here. Run “git fetch” or “git push” in a terminal to sign in, then try again."
        ));
    }
    if line.contains("Permission denied (publickey") {
        return Some(
            "The remote didn’t accept an SSH key from here. Run “git fetch” in a terminal, in case a key only needs unlocking; otherwise add one to your account there."
                .to_owned(),
        );
    }
    (line == "Host key verification failed.").then(|| {
        "SSH doesn’t recognize the remote’s host key. Run “git fetch” in a terminal to check it, then try again.".to_owned()
    })
}

/// `rest` follows the line that says signing failed, with what gpg said.
fn unsigned<'a>(mut rest: impl Iterator<Item = &'a str>) -> String {
    let why = rest
        .find_map(|line| line.strip_prefix("gpg: signing failed: "))
        .map(|why| format!(" ({why})"))
        .unwrap_or_default();
    format!(
        "Git couldn’t sign the commit{why}. If the key needs unlocking, commit once in a terminal, then try again here."
    )
}

#[cfg(test)]
mod tests {
    use super::git_remedy;

    fn remedy(said: &str) -> Option<String> {
        git_remedy(&said.lines().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn a_lock_left_behind_is_named() {
        for (said, lock) in [
            (
                "fatal: Unable to create '/srv/demo/.git/index.lock': File exists.\n\
                 Another git process seems to be running in this repository, or the lock file may be stale",
                "/srv/demo/.git/index.lock",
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
        assert_eq!(
            remedy("remote: fatal: Unable to create '/srv/x.git/shallow.lock': File exists."),
            None,
            "the remote's files can't be deleted here"
        );
        assert_eq!(
            remedy("fatal: Unable to create '/srv/demo/.git/index.lock': Permission denied"),
            None
        );
        assert_eq!(remedy("error: 'notes': File exists"), None);
    }

    #[test]
    fn what_git_would_ask_a_terminal_for_is_said() {
        for (said, expected) in [
            (
                "Author identity unknown\n*** Please tell me who you are.\nRun\n\
                 fatal: no email was given and auto-detection is disabled",
                "whose name",
            ),
            (
                "fatal: could not read Username for 'https://git.example.com': terminal prompts disabled",
                "no saved sign-in for https://git.example.com,",
            ),
            (
                "git@git.example.com: Permission denied (publickey).\n\
                 fatal: Could not read from remote repository.",
                "SSH key",
            ),
            ("Host key verification failed.", "host key"),
            (
                "error: gpg failed to sign the data:\n[GNUPG:] KEY_CONSIDERED 0 0\n\
                 gpg: signing failed: No pinentry\nfatal: failed to write commit object",
                "sign the commit (No pinentry).",
            ),
        ] {
            let remedy = remedy(said).expect(said);
            assert!(remedy.contains(expected), "{remedy}");
        }
        assert_eq!(remedy("lint: file.txt:1 trailing space"), None);
    }
}
