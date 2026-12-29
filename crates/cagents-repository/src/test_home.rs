//! Keeps this crate's tests out of the home of the person who runs them: a read
//! of GitHub takes gh's sign-in file into its fingerprint, and Git its
//! settings, whatever answers the read. The shared library's tests have a home
//! made for them, by code that this crate is beneath; these need none.

use std::env;

const NOWHERE: &str = "/nonexistent/cagents-repository-tests";

#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static LEAVE: extern "C" fn() = leave;

extern "C" fn leave() {
    // A test that runs this binary again chooses what its child finds.
    if env::var_os("HOME").is_some_and(|home| home == NOWHERE) {
        return;
    }
    // SAFETY: this runs before `main`, while the process has one thread.
    unsafe {
        env::set_var("HOME", NOWHERE);
        for variable in [
            "GH_CONFIG_DIR",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GITHUB_ENTERPRISE_TOKEN",
            "XDG_CACHE_HOME",
            "XDG_CONFIG_HOME",
            "XDG_STATE_HOME",
        ] {
            env::remove_var(variable);
        }
    }
}

#[test]
fn a_read_finds_no_sign_in_of_the_person_who_runs_the_tests() {
    assert_eq!(env::var_os("HOME").unwrap(), NOWHERE);
    for variable in ["GH_CONFIG_DIR", "GH_TOKEN", "XDG_CONFIG_HOME"] {
        assert_eq!(env::var_os(variable), None, "{variable}");
    }
}
