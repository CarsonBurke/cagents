//! Command execution for the cagents CLI.
#![cfg_attr(
    test,
    allow(
        clippy::cloned_ref_to_slice_refs,
        reason = "an assertion's expected `[value.clone()]` reads as the value it expects"
    )
)]

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

mod control;
mod mobile_bridge;

pub use control::run_from;

cagents::test_binary_setup!();

#[cfg(test)]
mod hosted_probe {
    #[test]
    fn fails_on_purpose() {
        panic!("this test fails on purpose");
    }
}
