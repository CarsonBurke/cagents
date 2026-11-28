//! An executable's version is stamped before the constructors that serve in
//! place of `main`, as the terminal and native holders' do: a holder records
//! the version of the executable it was started from.

use std::{process::Command, sync::OnceLock};

cagents::stamp_version!();

static SEEN_BEFORE_MAIN: OnceLock<&'static str> = OnceLock::new();

extern "C" fn read_version_before_main() {
    let _ = SEEN_BEFORE_MAIN.set(cagents::version());
}

// The holders' constructors are in the unprioritized `.init_array` too.
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static READ_VERSION_BEFORE_MAIN: extern "C" fn() = read_version_before_main;

#[test]
fn a_constructor_serving_before_main_sees_the_stamped_version() {
    let seen = *SEEN_BEFORE_MAIN.get().expect("the constructor ran");
    assert!(!seen.ends_with("+unstamped"), "{seen}");
    assert_eq!(seen, cagents::version());
}

#[test]
fn the_cli_reports_the_version_stamped_for_its_package() {
    let output = Command::new(env!("CARGO_BIN_EXE_cagents"))
        .env_clear()
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::str::from_utf8(&output.stdout).unwrap(),
        format!("cagents {}\n", cagents::version())
    );
    assert!(output.stderr.is_empty(), "{output:?}");
}
