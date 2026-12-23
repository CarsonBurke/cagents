//! A trial of how a crashing test program is reported.
#[test]
fn crashes_once() {
    let seen = std::env::temp_dir().join("trial-crashes-once");
    if std::fs::File::create_new(seen).is_ok() {
        std::process::abort();
    }
}
