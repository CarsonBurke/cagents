//! Whether a daemon that doesn't answer seems to be waiting for storage. The
//! kernel shows it in `/proc`, which is answered from memory, so it can be told
//! while the disk itself answers nobody.
use std::{collections::BTreeSet, io, path::Path, time::Duration};

/// How many looks in a row must find one thread in the same wait, and how far
/// apart. A disk that keeps up ends each wait well within the time they span.
const LOOKS: u32 = 5;
const BETWEEN: Duration = Duration::from_millis(500);

/// A wait only the kernel can end: the thread in it, and how often that thread
/// had been switched out by then, which tells one long wait from many short.
type Wait = (u32, u64);

/// Whether a thread of the selected daemon stays in one uninterruptible wait
/// for about two seconds. That is most often a disk or a network drive that
/// doesn't answer, though the kernel doesn't say, nor whether the reply that
/// is missing needs that thread.
pub(super) fn holds_up_daemon() -> bool {
    let daemon = crate::daemon::RuntimePaths::discover()
        .and_then(|paths| crate::daemon::serving_pid(&paths));
    daemon.is_ok_and(|daemon| {
        let threads = Path::new("/proc").join(daemon.to_string()).join("task");
        stays_waiting(|| waits(&threads), || std::thread::sleep(BETWEEN))
    })
}

fn stays_waiting(
    mut look: impl FnMut() -> io::Result<BTreeSet<Wait>>,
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
        stuck.retain(|wait| now.contains(wait));
    }
    !stuck.is_empty()
}

/// The uninterruptible waits of the threads under `threads`.
fn waits(threads: &Path) -> io::Result<BTreeSet<Wait>> {
    Ok(std::fs::read_dir(threads)?
        .filter_map(Result::ok)
        .filter_map(|thread| {
            let id = thread.file_name().to_str()?.parse().ok()?;
            // One that ended meanwhile waits for nothing.
            let status = std::fs::read(thread.path().join("status")).ok()?;
            Some((id, uninterruptible(&String::from_utf8_lossy(&status))?))
        })
        .collect())
}

/// How often a thread with this `status` had been switched out, if it is in an
/// uninterruptible wait. The kernel escapes line breaks in the thread's name.
fn uninterruptible(status: &str) -> Option<u64> {
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
            .map(str::trim)
    };
    if !field("State")?.starts_with('D') {
        return None;
    }
    let voluntary: u64 = field("voluntary_ctxt_switches")?.parse().ok()?;
    let forced: u64 = field("nonvoluntary_ctxt_switches")?.parse().ok()?;
    Some(voluntary + forced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_wait_that_never_ends_holds_a_daemon_up() {
        let looks = |looks: [&[Wait]; LOOKS as usize]| {
            let mut looks = looks.into_iter();
            stays_waiting(
                || Ok(looks.next().unwrap().iter().copied().collect()),
                || (),
            )
        };
        let (a, b) = ((1, 7), (2, 7));
        assert!(looks([&[a, b], &[b], &[b, (3, 1)], &[b], &[b]]));
        // A busy disk has some thread waiting at every look, but not one, or
        // one that got through a wait and is in the next.
        assert!(!looks([&[a], &[b], &[a], &[b], &[a]]));
        assert!(!looks([
            &[(1, 7)],
            &[(1, 8)],
            &[(1, 9)],
            &[(1, 10)],
            &[(1, 11)]
        ]));
        assert!(!looks([&[b], &[b], &[b], &[b], &[]]));
        assert!(!looks([&[], &[b], &[b], &[b], &[b]]));
        assert!(!stays_waiting(
            || Err(io::ErrorKind::NotFound.into()),
            || ()
        ));
    }

    #[test]
    fn a_wait_is_read_from_the_threads_status() {
        let directory = tempfile::tempdir().unwrap();
        for (thread, name, state) in [
            ("10", "cagentsd", "S (sleeping)"),
            ("11", "State: D", "R (running)"),
            ("12", "sqlite", "D (disk sleep)"),
        ] {
            let thread = directory.path().join(thread);
            std::fs::create_dir(&thread).unwrap();
            std::fs::write(
                thread.join("status"),
                format!(
                    "Name:\t{name}\nState:\t{state}\nThreads:\t3\n\
                     voluntary_ctxt_switches:\t40\nnonvoluntary_ctxt_switches:\t2\n"
                ),
            )
            .unwrap();
        }
        std::fs::create_dir(directory.path().join("13")).unwrap();
        assert_eq!(waits(directory.path()).unwrap(), BTreeSet::from([(12, 42)]));
    }

    /// This kernel's own `/proc` reads as expected: each thread here has the
    /// fields, and none stays in one wait.
    #[cfg(target_os = "linux")]
    #[test]
    fn this_kernels_status_has_the_fields() {
        let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
        assert_eq!(uninterruptible(&status), None);
        let waiting = status.replacen("State:\tR", "State:\tD", 1);
        assert!(uninterruptible(&waiting).is_some());
    }
}
