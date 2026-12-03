//! Names of tests that a test runs again in a child harness.

/// The name libtest gives `$test`, a test function of the calling module, for
/// a child harness that selects it alone with `--exact`. Libtest names an
/// integration test by its module path below the test crate's root, which
/// `module_path!()` begins with.
macro_rules! test_name {
    ($test:ident) => {{
        let _ = $test;
        match module_path!().split_once("::") {
            Some((_, module)) => format!("{module}::{}", stringify!($test)),
            None => stringify!($test).to_owned(),
        }
    }};
}
