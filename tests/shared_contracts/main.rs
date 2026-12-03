//! The shared library's integration contracts, in one test binary per lane so
//! the library is linked once rather than once per contract. Each contract
//! selects the lanes it runs in with its own `cfg`. `latency_disabled` stays
//! a binary of its own: it installs a counting global allocator.

#[macro_use]
#[allow(unused_macros, reason = "the CLI lane builds none of its callers")]
#[path = "../support/test_name.rs"]
mod test_name;

// `support/isolated_git.rs`, which the library also includes, names the
// process module from its crate's root.
#[cfg(all(
    target_os = "linux",
    feature = "ui",
    not(feature = "integrated-browser")
))]
use cagents::process;

mod account_cache_contract;
mod iced_tree_reconciliation;
mod mobile_api_contract;
mod repository_git_contract;
mod repository_scale_contract;
