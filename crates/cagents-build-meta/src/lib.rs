//! Build metadata and stated-version helpers shared by the workspace's build
//! scripts and executables.

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

pub mod checkout_metadata;
pub mod stated_version;
