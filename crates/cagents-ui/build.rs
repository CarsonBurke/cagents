//! Stamps the checkout metadata so this companion reports the same product
//! version as the CLI. See `crates/cagents-cli/build.rs` for metadata precedence.

// A runtime env watch reruns the script, but its compiled body must also follow
// the checkout when Cargo shares path-package artifacts across worktrees.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use std::path::PathBuf;

use cagents_build_meta::checkout_metadata::stamp_checkout_metadata;

fn main() {
    // The UI trace says when the application's own crates are unoptimized,
    // as `dev-runtime` leaves them, since its timings are inflated then.
    println!(
        "cargo:rustc-env=CAGENTS_UI_OPT_LEVEL={}",
        std::env::var("OPT_LEVEL").expect("cargo sets OPT_LEVEL")
    );
    println!("cargo:rerun-if-env-changed=CAGENTS_CHECKOUT_ROOT");
    println!("cargo:rerun-if-env-changed=CAGENTS_BUILD_METADATA_SUPPLIED");
    if std::env::var_os("CAGENTS_BUILD_METADATA_SUPPLIED").is_some_and(|value| value == "1") {
        return;
    }
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"),
    );
    stamp_checkout_metadata(&manifest.join("../.."));
}
