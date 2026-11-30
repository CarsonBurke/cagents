//! Lets the CEF host find libcef where scripts/cef-dist prepared it.
//!
//! The vendored cef-dll-sys links libcef in place rather than copying it
//! beside the executable, so the host records that directory twice: as a
//! RUNPATH entry after `$ORIGIN`, where a package installs libcef beside the
//! executable, and as `CAGENTS_CEF_DIR`, where the host finds CEF's resources
//! when they are not beside it.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var_os("CARGO_FEATURE_ENGINE").is_none() {
        return;
    }
    let directory = std::env::var("DEP_CEF_DLL_WRAPPER_CEF_DIR")
        .expect("cef-dll-sys reports the CEF distribution's directory");
    println!("cargo::rustc-link-arg-bins=-Wl,-rpath,$ORIGIN:{directory}");
    println!("cargo::rustc-env=CAGENTS_CEF_DIR={directory}");
}
