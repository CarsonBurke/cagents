//! How everything starts cagents, on any day: the selected version and, if
//! that one cannot run at all, the one before it.

use crate::{Install, Lock, Result};
use std::{
    fs,
    os::unix::{fs::MetadataExt, process::ExitStatusExt},
    process::ExitStatus,
};

pub(crate) const NAME: &str = "start";
const TEXT: &str = include_str!("start.sh");
/// What a program ends with to say that this version cannot run here.
pub const CANNOT_RUN: u8 = 70;
/// Set only when `start` or daemon startup falls back to `previous` because
/// `current` could not run at all, naming that broken `current` folder.
pub const REPLACED_CURRENT_ENV: &str = "CAGENTS_REPLACED_CURRENT";

/// Whether a program that ended like this could not run at all, so that the
/// version before it is to be started instead. One that somebody ended could.
pub fn cannot_run(status: ExitStatus) -> bool {
    match (status.code(), status.signal()) {
        // A shell in between says 126 or 127 for one it could not start.
        (Some(code), _) => code == i32::from(CANNOT_RUN) || matches!(code, 126 | 127),
        (None, Some(signal)) => matches!(
            signal,
            libc::SIGILL
                | libc::SIGTRAP
                | libc::SIGABRT
                | libc::SIGBUS
                | libc::SIGFPE
                | libc::SIGSEGV
        ),
        (None, None) => false,
    }
}

impl Install {
    /// Puts the small script `PREFIX/start` in place, or renews one from
    /// another version. It is [`cannot_run`] for whoever starts cagents
    /// without a program of ours: the login, systemd, launchd, SSH.
    pub fn write_starter(&self, lock: &Lock) -> Result<()> {
        self.check(lock)?;
        let path = self.prefix().join(NAME);
        let same = fs::symlink_metadata(&path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.mode() & 0o777 == 0o755)
            && fs::read(&path).is_ok_and(|bytes| bytes == TEXT.as_bytes());
        if same {
            return Ok(());
        }
        self.replace(NAME, TEXT.as_bytes(), 0o755)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::tests::{Fixture, write_program};
    use std::process::Command;

    #[test]
    fn only_a_version_that_cannot_run_is_passed_over() {
        let (fixture, trees) = Fixture::new(&["0.2.20", "0.2.21"]);
        let (install, lock) = (&fixture.install, fixture.lock());
        install.write_starter(&lock).unwrap();
        install.write_starter(&lock).unwrap();
        let starter = install.prefix().join(NAME);
        let mode = fs::metadata(&starter).unwrap().mode();
        assert_eq!(mode & 0o777, 0o755);
        let start = || {
            // Another test may be starting a program while this one still
            // has the script open, and then it cannot be run by itself.
            let output = Command::new("/bin/sh")
                .arg(&starter)
                .args(["cagents", "daemon", "a b"])
                .current_dir("/")
                .output()
                .unwrap();
            let text = String::from_utf8(output.stdout).unwrap();
            (output.status, text)
        };
        let new = trees[1].program("cagents");
        let faulty = "#!/bin/sh\nexit 70\n";

        // The first version has none before it.
        assert_eq!(start().1, "0.2.20 daemon a b\n");
        write_program(&trees[0].program("cagents"), faulty);
        assert_eq!(start().0.code(), Some(70));
        write_program(
            &trees[0].program("cagents"),
            "#!/bin/sh\necho \"older ${CAGENTS_REPLACED_CURRENT-} $*\"\n",
        );

        install.keep(&lock, &trees[1]).unwrap();
        assert_eq!(start().1, "0.2.21 daemon a b\n");
        // A stale caller marker is cleared before starting a healthy `current`.
        write_program(
            &new,
            "#!/bin/sh\necho \"current ${CAGENTS_REPLACED_CURRENT-} $*\"\n",
        );
        let output = Command::new("/bin/sh")
            .arg(&starter)
            .args(["cagents", "daemon", "a b"])
            .env(REPLACED_CURRENT_ENV, "stale-version")
            .current_dir("/")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "current  daemon a b\n"
        );
        let broken_name = trees[1].name().to_owned();
        for (ends, passed_over) in [
            ("exit 0", false),
            ("exit 1", false),
            ("exit 3", false),
            ("exit 70", true),
            ("exit 126", true),
            ("exit 127", true),
            ("kill -ILL $$", true),
            ("kill -TRAP $$", true),
            ("kill -ABRT $$", true),
            ("kill -BUS $$", true),
            ("kill -FPE $$", true),
            ("kill -SEGV $$", true),
            ("kill -TERM $$", false),
            ("kill -KILL $$", false),
        ] {
            // Without leaving the memory of each behind.
            write_program(&new, &format!("#!/bin/sh\nulimit -c 0\n{ends}\n"));
            let itself = Command::new(&new).status().unwrap();
            assert_eq!(cannot_run(itself), passed_over, "{ends}");
            let (status, text) = start();
            assert_eq!(status.success(), passed_over || ends == "exit 0", "{ends}");
            let expected = if passed_over {
                format!("older {broken_name} daemon a b\n")
            } else {
                String::new()
            };
            assert_eq!(text, expected, "{ends}");
        }
        for damaged in ["#!/none\n", ""] {
            write_program(&new, damaged);
            assert_eq!(start().1, format!("older {broken_name} daemon a b\n"));
        }
        fs::remove_file(&new).unwrap();
        assert_eq!(start().1, format!("older {broken_name} daemon a b\n"));

        // A stale caller marker is cleared when `current` does not name a version.
        fs::remove_file(install.prefix().join("current")).unwrap();
        let output = Command::new("/bin/sh")
            .arg(&starter)
            .args(["cagents", "daemon", "a b"])
            .env(REPLACED_CURRENT_ENV, "stale-version")
            .current_dir("/")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "older  daemon a b\n"
        );
    }
}
