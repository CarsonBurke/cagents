//! The command line's integration contracts, in one test binary so the
//! workspace libraries are linked once rather than once per contract.
//! `version_stamp_contract` stays a binary of its own: its constructor stamps
//! the whole process's version before `main`.

#[macro_use]
#[path = "../../../../tests/support/test_name.rs"]
mod test_name;
#[cfg(target_os = "linux")]
#[path = "../../../../tests/support/user_fixture.rs"]
mod user_fixture;

mod ceditor_install_contract;
mod cli_help_contracts;
mod cli_image_asset_contracts;
mod cli_list_contracts;
mod cli_read_contracts;
mod installer_guard_contract;
mod installer_lifecycle_contract;
mod linear_cli_contract;
mod startup_environment_contract;
mod ui_launch_handshake_contract;
