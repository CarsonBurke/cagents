//! A trial of how a failing test is reported.
#[test]
fn passes() {}

#[test]
fn fails() {
    panic!("on purpose");
}
