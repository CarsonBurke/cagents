//! How the C library's allocator keeps memory for a process's threads.

/// How many arenas a process with many threads keeps its small allocations
/// in: enough that threads rarely wait for each other.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const ARENAS: libc::c_int = 8;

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
    if std::env::var_os("MALLOC_ARENA_MAX").is_none()
        && std::env::var_os("GLIBC_TUNABLES")
            .is_none_or(|tunables| !tunables.to_string_lossy().contains("arena_max"))
    {
        // SAFETY: mallopt takes no pointers and the allocator's own lock.
        unsafe { libc::mallopt(libc::M_ARENA_MAX, ARENAS) };
    }
}
