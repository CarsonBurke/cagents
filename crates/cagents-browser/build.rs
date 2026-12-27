//! Lets the CEF host find libcef where scripts/cef-dist prepared it.
//!
//! The vendored cef-dll-sys links libcef in place rather than copying it
//! beside the executable, so a development host records that directory twice:
//! as a RUNPATH entry after `$ORIGIN`, where a package installs libcef beside
//! the executable, and as `CAGENTS_CEF_DIR`, where the host finds CEF's
//! resources when they are not beside it.
//!
//! A release names no directory of the machine that built it:
//! `CAGENTS_CEF_RUNPATH=origin`, which scripts/package-linux.sh sets, makes
//! the RUNPATH exactly `$ORIGIN` and records no `CAGENTS_CEF_DIR`, so the
//! packaged host loads libcef and its resources only from beside itself.
//!
//! It also stamps the checkout's build metadata, as the other executables of
//! the matched set do, so `cagents-browser --version` states the same version
//! as they do. Only the host executable is stamped: the UI lanes use this
//! package without `engine`, and a stamp there would rebuild them on every
//! commit.

// Ties this build to the checkout it was built in; see
// scripts/qualify-checkout-cache.py.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use std::path::PathBuf;

use cagents_build_meta::checkout_metadata::stamp_checkout_metadata;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_ENGINE").is_none() {
        return;
    }
    // RUNPATH rather than the older RPATH, which would outrank
    // LD_LIBRARY_PATH, whatever the linker's default.
    println!("cargo::rustc-link-arg-bins=-Wl,--enable-new-dtags");
    println!("cargo::rerun-if-env-changed=CAGENTS_CEF_RUNPATH");
    match std::env::var_os("CAGENTS_CEF_RUNPATH") {
        Some(value) if value == "origin" => {
            println!("cargo::rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
        }
        Some(value) => panic!("CAGENTS_CEF_RUNPATH must be `origin` or unset, not {value:?}"),
        None => {
            let directory = std::env::var("DEP_CEF_DLL_WRAPPER_CEF_DIR")
                .expect("cef-dll-sys reports the CEF distribution's directory");
            println!("cargo::rustc-link-arg-bins=-Wl,-rpath,$ORIGIN:{directory}");
            println!("cargo::rustc-env=CAGENTS_CEF_DIR={directory}");
        }
    }

    // See `crates/cagents-cli/build.rs` for metadata precedence.
    println!("cargo::rerun-if-env-changed=CAGENTS_CHECKOUT_ROOT");
    println!("cargo::rerun-if-env-changed=CAGENTS_BUILD_METADATA_SUPPLIED");
    if std::env::var_os("CAGENTS_BUILD_METADATA_SUPPLIED").is_some_and(|value| value == "1") {
        return;
    }
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    );
    stamp_checkout_metadata(&manifest.join("../.."));
}
