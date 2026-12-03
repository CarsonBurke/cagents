//! The application's integration contracts, in one test binary so the
//! application and its libraries are linked once rather than once per
//! contract.

mod browser_capability_contract;
#[cfg(feature = "integrated-browser")]
mod browser_engine_thread;
mod dropdown_keyboard;
mod native_accessibility_button_routing;
mod session_restore_contract;
mod startup_environment_contract;
mod ui_process_identity_contract;
