//! A trial of how a failing test is reported.
#[test]
fn passes() {}

#[test]
fn always_fails() {
    panic!("on purpose");
}

#[test]
fn fails_once() {
    let seen = std::env::temp_dir().join("trial-fails-once");
    assert!(std::fs::File::create_new(seen).is_err(), "the first time");
}
