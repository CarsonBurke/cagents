//! Links the pinned CEF distribution that `scripts/cef-dist` prepares.
//!
//! Upstream downloads a distribution when it finds none, checked only against
//! the SHA-1 the CEF build index lists, and copies its 1.5 GB runtime into
//! every target directory. This build script does neither: it asks
//! `scripts/cef-dist` for the distribution, which prepares it once per host
//! under a lock from the SHA-256 pinned in the repository, and links it in
//! place. See README.cagents.md.

// Ties this build to the checkout it was built in; see
// scripts/qualify-checkout-cache.py.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

fn main() {
    println!("cargo:rerun-if-env-changed=CAGENTS_CHECKOUT_ROOT");
    #[cfg(not(feature = "dox"))]
    if let Err(message) = link() {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}

#[cfg(not(feature = "dox"))]
fn link() -> Result<(), String> {
    use std::{env, path::PathBuf, process::Command};

    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-env-changed=CEF_PATH");
    println!("cargo::rerun-if-env-changed=CEF_DOWNLOAD_URL");

    let os = env::var("CARGO_CFG_TARGET_OS").map_err(|error| error.to_string())?;
    if os != "linux" {
        return Err(format!(
            "cagents links CEF only on Linux so far, not for target OS {os}"
        ));
    }
    // .cargo/config.toml sets it for every build in the repository.
    let root = env::var_os("CAGENTS_CHECKOUT_ROOT")
        .map(PathBuf::from)
        .ok_or("CAGENTS_CHECKOUT_ROOT is unset; build inside the cagents checkout")?;
    let script = root.join("scripts/cef-dist");
    println!("cargo::rerun-if-changed={}", script.display());

    let output = Command::new(&script)
        .arg("ensure")
        .output()
        .map_err(|error| format!("could not run {}: {error}", script.display()))?;
    // Its progress and errors are the build's.
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        return Err(format!("{} ensure failed ({})", script.display(), output.status));
    }
    let cef_dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());

    // cef-dist pins the distribution and Cargo.toml pins this crate: the
    // version in this crate's build metadata (158.0.6 in 158.0.0+158.0.6)
    // must name the directory it prepared.
    let package_version = env::var("CARGO_PKG_VERSION").map_err(|error| error.to_string())?;
    let cef_version = package_version
        .split_once('+')
        .map_or(package_version.as_str(), |(_, version)| version);
    let prepared = cef_dir
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str());
    if prepared != Some(cef_version) {
        return Err(format!(
            "scripts/cef-dist prepared {}, but cef-dll-sys {package_version} needs CEF {cef_version}; \
             bump them together",
            cef_dir.display()
        ));
    }

    let marker = cef_dir.join("archive.json");
    println!("cargo::rerun-if-changed={}", marker.display());
    let cef_dir = cef_dir.to_string_lossy().into_owned();
    // `cagents-browser`'s build script reads it, as DEP_CEF_DLL_WRAPPER_CEF_DIR,
    // to find libcef at run time.
    println!("cargo::metadata=CEF_DIR={cef_dir}");
    println!("cargo::metadata=CEF_API_VERSION={}", cef_api_version_last(&cef_dir)?);
    println!("cargo::rustc-link-search=native={cef_dir}");
    // The Rust bindings call CEF's C API directly, so Linux needs neither the
    // C++ wrapper nor a CMake build.
    println!("cargo::rustc-link-lib=dylib=cef");
    Ok(())
}

/// `CEF_API_VERSION_LAST` from the distribution's generated
/// `include/cef_api_versions.h`: the newest versioned (non-experimental) API
/// it supports, written there as `#define CEF_API_VERSION_LAST
/// CEF_API_VERSION_15101`.
#[cfg(not(feature = "dox"))]
fn cef_api_version_last(cef_dir: &str) -> Result<u32, String> {
    let header = std::path::Path::new(cef_dir).join("include/cef_api_versions.h");
    let contents = std::fs::read_to_string(&header)
        .map_err(|error| format!("could not read {}: {error}", header.display()))?;
    contents
        .lines()
        .find_map(|line| {
            line.strip_prefix("#define CEF_API_VERSION_LAST ")?
                .trim()
                .strip_prefix("CEF_API_VERSION_")?
                .parse()
                .ok()
        })
        .ok_or_else(|| format!("no CEF_API_VERSION_LAST in {}", header.display()))
}
