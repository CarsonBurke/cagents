//! The library harness's view of the retained-fixture supervisor shared with
//! the integration tests, plus what only the library's own tests need.

#[path = "../tests/support/retained_fixture.rs"]
mod supervisor;
pub use supervisor::*;

/// `OWNER_ENV` and its value, for `Command::envs` after `env_clear()`.
/// Only the host lane's same-test reexecs clear their environment.
#[cfg(feature = "host")]
pub fn owner_env() -> Option<(&'static str, std::ffi::OsString)> {
    std::env::var_os(OWNER_ENV).map(|value| (OWNER_ENV, value))
}

/// Start the supervised test worker with an explicitly constructed environment.
/// The harness and supervisor retain their own environments. The caller must
/// supply the fixture's inputs; the supervisor adds the exact worker selector.
#[cfg(all(feature = "host", target_os = "linux"))]
pub fn run_isolated_with_worker_environment(
    environment: impl IntoIterator<Item = (&'static str, std::ffi::OsString)>,
) -> bool {
    supervisor::run_isolated_with_worker(supervisor::DEFAULT_TIMEOUT, |command| {
        command.env_clear().envs(environment);
    })
}

/// Let the supervisor own the worker's scratch directory. Keep it, among a
/// bounded number of others, if the test fails or if the supervisor cannot
/// prove the family has been reaped.
#[cfg(all(feature = "host", target_os = "linux"))]
pub fn run_isolated_with_scratch(parent: &std::path::Path, variable: &str, prefix: &str) -> bool {
    let mut scratch = None;
    let isolated = supervisor::run_isolated_with_worker(supervisor::DEFAULT_TIMEOUT, |command| {
        let directory = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)
            .expect("create private fixture scratch directory");
        eprintln!(
            "retained fixture scratch directory: {}",
            directory.path().display()
        );
        command.env(variable, directory.path());
        scratch = Some(crate::test_fixture::KeptOnFailure::new(directory));
    });
    if let Some(directory) = scratch {
        // Only the supervisor configured the worker. A successful return
        // here follows both the worker's pass and Family::finish's cleanup.
        let path = directory.path().to_owned();
        directory.close().unwrap_or_else(|error| {
            panic!(
                "could not remove settled fixture {}: {error}",
                path.display()
            )
        });
    }
    isolated
}

/// Darwin has no subreaper to run the fixture under, so this fails closed.
#[cfg(all(feature = "host", target_os = "macos"))]
pub fn run_isolated_with_scratch(
    _parent: &std::path::Path,
    _variable: &str,
    _prefix: &str,
) -> bool {
    supervisor::run_isolated()
}
