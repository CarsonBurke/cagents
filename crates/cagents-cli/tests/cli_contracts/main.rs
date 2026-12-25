//! The command line's integration contracts, in one test binary so the
//! workspace libraries are linked once rather than once per contract.
//! `version_stamp_contract` stays a binary of its own: its constructor stamps
//! the whole process's version before `main`.

#[macro_use]
#[allow(unused_macros, reason = "every caller is Linux-only")]
#[path = "../../../../tests/support/test_name.rs"]
mod test_name;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "each contract uses part of the shared support")]
#[path = "../../../../tests/support/startup_environment.rs"]
mod startup_environment;
#[cfg(target_os = "linux")]
#[path = "../../../../tests/support/user_fixture.rs"]
mod user_fixture;

/// Copies an executable, mode included, in a `cp` child, so this process never
/// holds a writable descriptor to it. Every contract in this binary forks in
/// parallel, and a sibling's fork would inherit that descriptor until its child
/// execs; running the copy meanwhile fails with ETXTBSY.
#[cfg(target_os = "linux")]
fn copy_executable(from: impl AsRef<std::path::Path>, to: impl AsRef<std::path::Path>) {
    let (from, to) = (from.as_ref(), to.as_ref());
    let status = std::process::Command::new("cp")
        .args(["--preserve=mode", "--no-target-directory", "--"])
        .args([from, to])
        .status()
        .expect("run cp");
    assert!(
        status.success(),
        "copy {} to {}: {status}",
        from.display(),
        to.display()
    );
}

mod ceditor_install_contract;
mod cli_help_contracts;
mod cli_image_asset_contracts;
mod cli_list_contracts;
mod cli_read_contracts;
mod installer_guard_contract;
mod installer_lifecycle_contract;
mod language_server_contract;
mod linear_cli_contract;
mod startup_environment_contract;
mod ui_launch_handshake_contract;
