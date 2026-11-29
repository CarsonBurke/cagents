//! The `cagents` command line, which these tests drive beside the daemon.
//!
//! The CLI belongs to the `cagents-cli` package, and Cargo names only the host
//! package's executables to its tests. The build gate links it beside `cagentsd` before
//! any host test build (scripts/cargo-host-test-helper.py), so even a run
//! narrowed to one of these tests drives a command line built from the same
//! source as the daemon.

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub fn cagentsd() -> &'static Path {
    static DAEMON: OnceLock<PathBuf> = OnceLock::new();
    DAEMON.get_or_init(|| {
        option_env!("CARGO_BIN_EXE_cagentsd").map_or_else(
            || {
                PathBuf::from(
                    std::env::var_os("CAGENTS_TEST_RETAINED_ACTOR_HELPER")
                        .expect("run the host test through the build gate"),
                )
            },
            PathBuf::from,
        )
    })
}

pub fn cagents() -> &'static Path {
    static CLI: OnceLock<PathBuf> = OnceLock::new();
    CLI.get_or_init(|| {
        let cli = cagentsd().with_file_name("cagents");
        assert!(
            cli.is_absolute() && cli.is_file(),
            "{} is missing: run the host lane through the build gate, which builds it beside cagentsd (mise run test:host)",
            cli.display()
        );
        cli
    })
}
