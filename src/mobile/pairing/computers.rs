//! The keys of paired computers in `authorized_keys`: what
//! `cagents remote-access` adds for a computer that reaches this one through
//! `cagents-link`.
//!
//! A computer signs in as the person, to a shell, as they would themselves.
//! Its key is good only through the tunnel: sshd takes it only from this
//! computer, where the tunnel ends.
use super::{AuthorizedKeys, Line, PublicKey, appended, device_name, parse_line};

/// What starts the comment of a paired computer's line.
const COMMENT: &str = "cagents-computer ";
/// Where the tunnel's connections come from.
const FROM: &str = "127.0.0.1,::1";

impl AuthorizedKeys {
    /// Lets `key` sign in from this computer itself, under `name`.
    pub fn add_computer(&self, key: &PublicKey, name: &str) -> Result<(), String> {
        if !key.is_ed25519() {
            return Err("That computer's key isn't an Ed25519 one.".into());
        }
        self.edit(|current| {
            // sshd uses the first line for a key, whatever a later one says.
            if current
                .lines()
                .filter_map(parse_line)
                .any(|line| line.key == *key)
            {
                return Err("That computer's key is already in authorized_keys.".into());
            }
            let line = format!(
                "restrict,pty,from=\"{FROM}\" {} {COMMENT}{}",
                key.openssh(),
                computer_name(name)
            );
            Ok((Some(appended(current, &line)), ()))
        })
    }

    /// Removes the lines [`AuthorizedKeys::add_computer`] added for `key`.
    /// Its other lines, if any, stay, and are an error: they may let it in.
    pub fn remove_computer(&self, key: &PublicKey) -> Result<(), String> {
        let left = self.edit(|current| {
            let mut left = false;
            let next = current
                .split_inclusive('\n')
                .filter(|text| {
                    let Some(line) = parse_line(text).filter(|line| line.key == *key) else {
                        return true;
                    };
                    let kept = !is_computer(&line);
                    left |= kept;
                    kept
                })
                .collect();
            Ok((Some(next), left))
        })?;
        if left {
            return Err(format!(
                "{} has a line for that computer's key that cagents didn't write or that was changed since. Remove it yourself.",
                self.path().display()
            ));
        }
        Ok(())
    }
}

fn is_computer(line: &Line<'_>) -> bool {
    line.restricted() && line.option("command").is_none() && line.comment.starts_with(COMMENT)
}

/// `name`, which another computer chose, as one short line of plain text.
pub fn computer_name(name: &str) -> String {
    if name.chars().any(char::is_alphanumeric) {
        device_name(name)
    } else {
        "Computer".into()
    }
}

#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]
mod tests {
    use super::*;

    #[test]
    fn a_computers_key_is_added_for_the_tunnel_alone_and_removed_whole() {
        let home = tempfile::tempdir().unwrap();
        let keys = AuthorizedKeys::in_home(home.path());
        let key = PublicKey::ed25519(&[7; 32]);
        let own = PublicKey::ed25519(&[8; 32]);
        let before = format!("{} me@laptop\n", own.openssh());
        let private = |path: &std::path::Path, mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let directory = home.path().join(".ssh");
        std::fs::create_dir(&directory).unwrap();
        private(&directory, 0o700);
        std::fs::write(keys.path(), &before).unwrap();
        private(keys.path(), 0o600);

        keys.add_computer(&key, "Studio\nssh-ed25519 AAAA evil")
            .unwrap();
        let contents = keys.read().unwrap();
        assert_eq!(
            contents,
            format!(
                "{before}restrict,pty,from=\"127.0.0.1,::1\" {} cagents-computer Studio ssh-ed25519 AAAA evil\n",
                key.openssh()
            )
        );
        // A computer is not a phone, and is let in once.
        assert!(keys.phones().unwrap().is_empty());
        assert!(keys.add_computer(&key, "Again").is_err());
        // Nor does a key the person added themselves become one.
        assert!(keys.add_computer(&own, "Mine").is_err());
        // One that stays is said to.
        assert!(keys.remove_computer(&own).is_err());
        assert_eq!(keys.read().unwrap(), contents);

        keys.remove_computer(&key).unwrap();
        assert_eq!(keys.read().unwrap(), before);
    }

    #[test]
    fn a_name_is_plain_text_and_never_empty() {
        assert_eq!(computer_name("Mac\u{1b}[31m Studio\r\n"), "Mac31m Studio");
        assert_eq!(computer_name(" \u{202e}--"), "Computer");
    }
}
