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

#[test]
fn hangs_alone() {
    let seen = std::env::temp_dir().join("trial-hangs-alone");
    assert!(std::fs::File::create_new(seen).is_err(), "the first time");
    let slept = std::process::Command::new("sleep").arg("987").status();
    assert!(slept.is_ok());
}
