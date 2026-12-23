//! A trial of how a crashing test program is reported.
#[test]
fn crashes() {
    std::process::abort();
}
