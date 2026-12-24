//! Whether a daemon that doesn't answer is waiting for the disk. The kernel
//! shows it in `/proc`, which is answered from memory, so it can be told while
//! the disk itself answers nobody.
use std::{collections::BTreeSet, io, path::Path, time::Duration};

/// How many looks in a row must find one thread waiting, and how far apart.
/// Ordinary writes finish well within the second they span.
const LOOKS: u32 = 5;
const BETWEEN: Duration = Duration::from_millis(250);

/// Whether a thread of the selected daemon stays in a wait only the kernel can
/// end. For a daemon that serves local files and sockets, that is the disk.
/// Takes about a second.
pub(super) fn holds_up_daemon() -> bool {
    let daemon = || {
        let paths = crate::daemon::RuntimePaths::discover().ok()?;
        crate::daemon::lease_handoff::holder_pid(&paths)
            .ok()
            .flatten()
    };
    daemon().is_some_and(|daemon| {
        let threads = Path::new("/proc").join(daemon.to_string()).join("task");
        stays_waiting(|| waiting(&threads), || std::thread::sleep(BETWEEN))
    })
}

fn stays_waiting(
    mut look: impl FnMut() -> io::Result<BTreeSet<u32>>,
    mut pause: impl FnMut(),
) -> bool {
    let Ok(mut stuck) = look() else {
        return false;
    };
    for _ in 1..LOOKS {
        if stuck.is_empty() {
            return false;
        }
        pause();
        let Ok(now) = look() else {
            return false;
        };
        stuck.retain(|thread| now.contains(thread));
    }
    !stuck.is_empty()
}

/// The threads under `threads` in an uninterruptible wait.
fn waiting(threads: &Path) -> io::Result<BTreeSet<u32>> {
    Ok(std::fs::read_dir(threads)?
        .filter_map(Result::ok)
        .filter_map(|thread| {
            let id = thread.file_name().to_str()?.parse().ok()?;
            // One that ended meanwhile waits for nothing.
            let stat = std::fs::read(thread.path().join("stat")).ok()?;
            uninterruptible(&stat).then_some(id)
        })
        .collect())
}

/// The state follows the thread's name, which is in parentheses and may hold
/// some itself.
fn uninterruptible(stat: &[u8]) -> bool {
    stat.iter()
        .rposition(|byte| *byte == b')')
        .is_some_and(|name| stat[name + 1..].starts_with(b" D "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_thread_that_never_stops_waiting_is_held_up() {
        let looks = |looks: [&[u32]; LOOKS as usize]| {
            let mut looks = looks.into_iter();
            stays_waiting(
                || Ok(looks.next().unwrap().iter().copied().collect()),
                || (),
            )
        };
        assert!(looks([&[1, 2], &[2], &[2, 3], &[2], &[2]]));
        // A busy disk has some thread waiting at every look, but not one.
        assert!(!looks([&[1], &[2], &[1], &[2], &[1]]));
        assert!(!looks([&[2], &[2], &[2], &[2], &[]]));
        assert!(!looks([&[], &[2], &[2], &[2], &[2]]));
        assert!(!stays_waiting(
            || Err(io::ErrorKind::NotFound.into()),
            || ()
        ));
    }

    #[test]
    fn a_threads_wait_is_read_past_its_name() {
        let directory = tempfile::tempdir().unwrap();
        for (thread, stat) in [
            ("10", "10 (cagentsd) S 1 10"),
            ("11", "11 (a) D (b) R 1 10"),
            ("12", "12 (odd) name) D 1 10"),
        ] {
            let thread = directory.path().join(thread);
            std::fs::create_dir(&thread).unwrap();
            std::fs::write(thread.join("stat"), stat).unwrap();
        }
        std::fs::create_dir(directory.path().join("13")).unwrap();
        assert_eq!(waiting(directory.path()).unwrap(), BTreeSet::from([12]));
    }
}
