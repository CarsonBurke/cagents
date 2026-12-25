//! The shared library's integration contracts, in one test binary per lane so
//! the library is linked once rather than once per contract. Each contract
//! selects the lanes it runs in with its own `cfg`. `latency_disabled` stays
//! a binary of its own: it installs a counting global allocator.

#[macro_use]
#[allow(unused_macros, reason = "the CLI lane builds none of its callers")]
#[path = "../support/test_name.rs"]
mod test_name;

mod account_cache_contract;
mod mobile_api_contract;
