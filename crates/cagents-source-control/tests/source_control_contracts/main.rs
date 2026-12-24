//! Real-Git contracts of the shared repository service and the source-control
//! runner in front of it, in one test binary. Each contract selects the lanes
//! it runs in with its own `cfg`. They live here rather than with the shared
//! library's: depending on this package, even for tests, would make every test
//! of that library compile it twice.

#[macro_use]
#[allow(unused_macros, reason = "the host lane builds none of its callers")]
#[path = "../../../../tests/support/test_name.rs"]
mod test_name;

// `support/isolated_git.rs` names these modules from its crate's root.
#[cfg(all(target_os = "linux", feature = "ui"))]
use cagents::{process, test_fixture};

mod repository_git_contract;
mod repository_scale_contract;
