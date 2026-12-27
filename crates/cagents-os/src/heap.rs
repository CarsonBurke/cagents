//! How the C library's allocator keeps memory a process has freed.
use std::time::{Duration, Instant};

/// How many arenas a process with many threads keeps its small allocations
/// in: enough that threads rarely wait for each other.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const ARENAS: libc::c_int = 8;

/// The size from which an allocation gets a mapping of its own, which goes
/// back to the system the moment it is freed. High enough that ordinary
/// replies don't each pay for mapping and faulting in fresh pages.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const OWN_MAPPING: libc::c_int = 1024 * 1024;

/// How much free memory each arena keeps at its end for what comes next. As
/// much as [`OWN_MAPPING`], so that a block below it seldom goes back to the
/// system on its own, to be faulted in again by the next one.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const KEPT_AT_END: libc::c_int = 1024 * 1024;

/// How long after work that frees much [`Trim`] waits, so that the threads
/// finishing it, such as the one still sending its reply, have freed theirs.
const SETTLED: Duration = Duration::from_secs(2);

/// Has the threads of this process share a few arenas.
///
/// glibc otherwise gives nearly every thread its own, up to eight per CPU
/// core. What a thread frees stays in its arena, where a thread with another
/// arena can't use it, and the daemon has several threads for each open
/// conversation.
///
/// Call this before starting threads: an arena that exists stays. A person's
/// own choice in the environment holds.
pub fn share_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    set_unless_chosen("MALLOC_ARENA_MAX", "arena_max", libc::M_ARENA_MAX, ARENAS);
}

/// Has this process return large blocks it frees to the system.
///
/// Left to itself, glibc raises both limits with the largest block freed so
/// far: after one of 32 MiB, blocks up to that size come from the arenas, and
/// each arena keeps up to 64 MiB of free memory at its end. One long
/// transcript read on each of a few threads then holds hundreds of megabytes
/// for as long as the process runs. Setting either limit keeps both fixed.
///
/// A person's own choice in the environment holds.
pub fn return_large_blocks() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        set_unless_chosen(
            "MALLOC_MMAP_THRESHOLD_",
            "mmap_threshold",
            libc::M_MMAP_THRESHOLD,
            OWN_MAPPING,
        );
        set_unless_chosen(
            "MALLOC_TRIM_THRESHOLD_",
            "trim_threshold",
            libc::M_TRIM_THRESHOLD,
            KEPT_AT_END,
        );
    }
}

/// Sets one of the allocator's options unless the environment does, by its
/// own `variable` or by its name among glibc's tunables.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn set_unless_chosen(variable: &str, tunable: &str, option: libc::c_int, value: libc::c_int) {
    if std::env::var_os(variable).is_none()
        && std::env::var_os("GLIBC_TUNABLES")
            .is_none_or(|tunables| !tunables.to_string_lossy().contains(tunable))
    {
        // SAFETY: mallopt takes no pointers and the allocator's own lock.
        unsafe { libc::mallopt(option, value) };
    }
}

/// Returns the free pages between a process's live allocations to the system,
/// once, a little after work that freed much.
///
/// It walks every arena under that arena's lock, so it is for a process that
/// has just gone quiet, not for one with many busy threads.
#[derive(Default)]
pub struct Trim(Option<Instant>);

impl Trim {
    pub fn after_work(&mut self) {
        self.0 = Some(Instant::now() + SETTLED);
    }

    /// How long until [`Self::run_if_due`] has something to do, if ever.
    pub fn until_due(&self) -> Option<Duration> {
        self.0
            .map(|due| due.saturating_duration_since(Instant::now()))
    }

    /// Whether it was due.
    pub fn run_if_due(&mut self) -> bool {
        let due = self.0.is_some_and(|due| due <= Instant::now());
        if due {
            self.0 = None;
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            // SAFETY: malloc_trim only returns free heap pages to the system.
            unsafe {
                libc::malloc_trim(0)
            };
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trim_runs_once_after_the_latest_work_settles() {
        let mut trim = Trim::default();
        assert_eq!(trim.until_due(), None);
        assert!(!trim.run_if_due());
        trim.after_work();
        assert!(trim.until_due().is_some_and(|wait| wait <= SETTLED));
        assert!(!trim.run_if_due());
        trim.0 = Some(Instant::now());
        assert!(trim.run_if_due());
        assert_eq!(trim.until_due(), None);
        assert!(!trim.run_if_due());
    }

    /// glibc starts at 128 KiB and would raise its limit past a freed 24 MiB
    /// block, so a second one would come from the arena and stay there. The
    /// size is more than an arena has free after other tests, and less than
    /// the 32 MiB from which glibc always maps a block.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn a_large_block_keeps_its_own_mapping_after_another_was_freed() {
        const SIZE: usize = 24 * 1024 * 1024;
        return_large_blocks();
        for _ in 0..2 {
            // SAFETY: the block is only measured, then freed once.
            let usable = unsafe {
                let block = libc::malloc(SIZE);
                assert!(!block.is_null());
                let usable = libc::malloc_usable_size(block);
                libc::free(block);
                usable
            };
            // A mapping is whole pages, so with its header this one has most
            // of a page to spare. An arena rounds up to 16 bytes.
            assert!(usable - SIZE >= 1024, "{} to spare", usable - SIZE);
        }
    }
}
