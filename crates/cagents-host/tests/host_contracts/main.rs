//! The daemon's integration contracts, in one test binary so the workspace
//! libraries are linked once rather than once per contract. The opt-in
//! `codex_continuity_qualification` is a target of its own that only an
//! explicit `--test` selects.

#[macro_use]
#[allow(unused_macros, reason = "every caller is Linux-only")]
#[path = "../../../../tests/support/test_name.rs"]
mod test_name;

#[path = "../support/acp_settings.rs"]
mod acp_settings;
#[path = "../support/cli.rs"]
mod cli;
#[path = "../support/console_fixture.rs"]
mod console_fixture;
#[path = "../support/host_fixture.rs"]
mod host_fixture;
#[path = "../support/hosted_agent_cleanup.rs"]
mod hosted_agent_cleanup;
#[cfg(target_os = "linux")]
#[path = "../support/precheck_receipt_guardian.rs"]
mod precheck_receipt_guardian;
#[path = "../support/private_cli_capture.rs"]
mod private_cli_capture;
#[cfg(target_os = "linux")]
#[path = "../../../../tests/support/user_fixture.rs"]
mod user_fixture;

mod account_default_contract;
mod agent_console_contract;
mod automation_cli_contract;
mod automation_establishment_contract;
mod automation_precheck_contract;
mod comes_back_contract;
mod device_close_contract;
mod idle_write_budget_contract;
mod older_client_contract;
mod person_device_shell_contract;
mod person_shell_contract;
mod start_in_contract;
mod startup_environment_contract;
mod state_exclusion_contract;
mod store_maintenance_contract;
mod switch_contract;
mod terminal_load_contract;
mod terminal_metadata_contract;
mod try_out_contract;
mod upgrade_inspection_contract;
mod work_removal_contract;
