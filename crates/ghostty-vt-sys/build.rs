//! Builds libghostty-vt from Ghostty's signed release, or links an installed one.
//!
//! The release is the source tarball and its dependency tarball that
//! `upstream/SHA256SUMS` lists; `scripts/ghostty-vt-release verify` checks that
//! file against Ghostty's minisign key. Both tarballs are checked against it
//! here before use, and Zig builds offline from them (`--system`), for the
//! baseline CPU, with only the optional features the terminal uses.
//!
//! Zig's output is cached outside Cargo's target directory, keyed by every
//! input that changes it, so each checkout, profile and build slot on a
//! machine shares one build and Zig runs again only when one of those inputs
//! changes. Everything enters the cache by rename, and a failed or interrupted
//! build removes what it wrote, so the cache never holds a partial file under
//! a name it reads. See README.md for the environment this script reads.

use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

// Track the build-script compilation as well as its runtime rerun watch.
const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

const SUMS: &str = include_str!("upstream/SHA256SUMS");
const RELEASES: &str = "https://release.files.ghostty.org/libghostty-vt";
/// The optional parts of the library the terminal calls; the rest are left
/// out (their functions return `GHOSTTY_UNSUPPORTED`). Kitty graphics stays
/// out because nothing displays the images it would keep in memory.
const FEATURES: &str =
    "-all,+snapshot,+formatter,+selection,+render-state,+input-encode,+grid-introspection";
/// Bump when this script changes how it builds, to retire cached builds.
const RECIPE: &str = "1";
/// Cached builds unused this long are removed after a build.
const CACHE_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A download an earlier script left untouched this long has been abandoned.
const ABANDONED: Duration = Duration::from_secs(60 * 60);

fn main() {
    println!("cargo:rerun-if-env-changed=CAGENTS_CHECKOUT_ROOT");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=upstream/SHA256SUMS");
    for variable in [
        "GHOSTTY_VT_SYSTEM",
        "GHOSTTY_VT_CACHE_DIR",
        "GHOSTTY_VT_ARCHIVE_DIR",
        "GHOSTTY_VT_OPTIMIZE",
        "ZIG",
    ] {
        println!("cargo:rerun-if-env-changed={variable}");
    }

    match env::var("GHOSTTY_VT_SYSTEM").as_deref() {
        Err(_) | Ok("" | "0") => build_release(),
        Ok("1" | "dynamic") => link_system(false),
        Ok("static") => link_system(true),
        Ok(other) => panic!("GHOSTTY_VT_SYSTEM must be 1, dynamic or static, not {other:?}"),
    }
}

/// Links an installed libghostty-vt, as distribution packages do. The
/// bindings target the pinned release's ABI, which later releases of the same
/// major version only add to, so any of those will do.
fn link_system(statik: bool) {
    let name = if statik {
        "libghostty-vt-static"
    } else {
        "libghostty-vt"
    };
    let pinned = release().version;
    let mut parts = pinned
        .split('.')
        .map(|part| part.parse::<u32>().expect("release version"));
    let (major, minor) = (parts.next().unwrap(), parts.next().unwrap());
    let (oldest, next_major) = (format!("{major}.{minor}"), (major + 1).to_string());
    let library = pkg_config::Config::new()
        .range_version(oldest.as_str()..next_major.as_str())
        .statik(statik)
        .probe(name)
        .unwrap_or_else(|error| panic!("GHOSTTY_VT_SYSTEM: {error}"));
    emit_include(&library.include_paths);
}

struct Release {
    version: &'static str,
    source: (&'static str, &'static str),
    deps: (&'static str, &'static str),
}

fn release() -> Release {
    let sums: Vec<(&str, &str)> = SUMS
        .lines()
        .map(|line| {
            let (hash, name) = line
                .split_once("  ")
                .unwrap_or_else(|| panic!("malformed SHA256SUMS line {line:?}"));
            (name, hash)
        })
        .collect();
    let find = |name: &str| {
        sums.iter()
            .copied()
            .find(|(listed, _)| *listed == name)
            .unwrap_or_else(|| panic!("upstream/SHA256SUMS does not list {name}"))
    };
    let source = sums
        .iter()
        .copied()
        .find(|(name, _)| {
            name.strip_prefix("libghostty-vt-")
                .and_then(|rest| rest.strip_suffix(".tar.gz"))
                .is_some_and(|version| !version.ends_with("-deps"))
        })
        .expect("upstream/SHA256SUMS lists no source tarball");
    let version = &source.0["libghostty-vt-".len()..source.0.len() - ".tar.gz".len()];
    let deps = find(&format!("libghostty-vt-{version}-deps.tar.gz"));
    Release {
        version,
        source,
        deps,
    }
}

fn build_release() {
    let release = release();
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let target = env::var("TARGET").expect("TARGET");
    let host = env::var("HOST").expect("HOST");
    let zig = Zig::locate(env::var_os("ZIG").unwrap_or_else(|| "zig".into()));
    // Rerun when that Zig is replaced in place. Another Zig on PATH takes
    // effect at the next rerun; set ZIG to switch at once.
    println!("cargo:rerun-if-changed={}", zig.exe);
    let zig_target = (target != host).then(|| zig_target(&target));
    let optimize = optimize();

    let cache = cache_dir(&out_dir);
    let mut key = Sha256::new();
    for part in [
        RECIPE,
        release.source.1,
        release.deps.1,
        // The compiler and its standard library, by version and by location:
        // two installations of one version need not build alike.
        &zig.version,
        &zig.exe,
        &zig.lib_dir,
        // The Rust target, which also tells apart native builds of different
        // machines sharing one cache directory.
        &target,
        optimize,
        FEATURES,
    ] {
        key.update(part.as_bytes());
        key.update([0]);
    }
    let key = hex(&key.finalize()[..16]);
    let builds = cache.join("builds");
    let build = builds.join(&key);
    create_dir(&builds);

    // One build per key at a time; the others wait for it and reuse it. The
    // lock is held through the copy below, so another key's prune never
    // removes this build while it is read.
    let lock = lock_file(&builds.join(format!("{key}.lock")));
    lock.lock()
        .unwrap_or_else(|error| panic!("lock {}: {error}", builds.display()));
    if !complete(&build) {
        zig_build(
            &release, &cache, &build, &out_dir, &zig, zig_target, optimize,
        );
        prune(&builds, &key);
    }
    // Mark the build used, then copy it into OUT_DIR so a pruned cache never
    // breaks a later link of this target.
    let _ = File::options()
        .append(true)
        .open(build.join("complete"))
        .and_then(|file| file.set_modified(SystemTime::now()));
    let installed = out_dir.join("ghostty-vt");
    let copy = Scratch::new(out_dir.join("ghostty-vt.partial"));
    copy_tree(&build, copy.path());
    drop(lock);
    remove(&installed);
    rename(&copy.keep(), &installed);

    println!(
        "cargo:rustc-link-search=native={}",
        installed.join("lib").display()
    );
    println!("cargo:rustc-link-lib=static=ghostty-vt");
    emit_include(&[installed.join("include")]);
}

fn zig_build(
    release: &Release,
    cache: &Path,
    build: &Path,
    out_dir: &Path,
    zig: &Zig,
    zig_target: Option<&str>,
    optimize: &str,
) {
    let archives = archive_dir(cache, release.version);
    let work = Scratch::new(out_dir.join("ghostty-vt-work"));
    create_dir(work.path());
    for (name, hash) in [release.source, release.deps] {
        let archive = archive(&archives, name, hash);
        run(
            Command::new("tar")
                .arg("-xzf")
                .arg(&archive)
                .arg("-C")
                .arg(work.path()),
            "unpack libghostty-vt",
        );
    }
    let source = work
        .path()
        .join(format!("libghostty-vt-{}", release.version));
    let deps = work
        .path()
        .join(format!("libghostty-vt-{}-deps", release.version));
    // The caller holds this key's lock, so a staging directory already here
    // was left by a build that was killed.
    let staging = Scratch::new(build.with_extension("staging"));
    let builds = build.parent().expect("a build directory's parent");
    let earlier = format!("{}.staging-", build.file_name().unwrap().to_string_lossy());
    for entry in read_dir(builds) {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|file| file.starts_with(&earlier))
        {
            remove(&entry.path());
        }
    }
    let staging_path = staging.path();

    // Zig's global cache holds the compiled build runner and C dependency
    // objects. With --system it never fetches, so it never holds a package
    // archive, which Zig 0.17 can trip over; keeping it per Zig version
    // saves compiling the build runner again for each release and target.
    // Builds of different keys share it at once: Zig names its entries by a
    // hash of their inputs, its compiler included, and locks them itself.
    let global_cache = cache.join(format!("zig-{}", zig.version));
    let mut command = Command::new(&zig.exe);
    command
        .arg("build")
        .arg("--prefix")
        .arg(staging_path)
        .arg("--system")
        .arg(&deps)
        .arg("--cache-dir")
        .arg(work.path().join("zig-cache"))
        .arg(format!("-Doptimize={optimize}"))
        .arg("-Dcpu=baseline")
        .arg(format!("-Dvt-features={FEATURES}"))
        .arg("-Demit-xcframework=false")
        .env("ZIG_GLOBAL_CACHE_DIR", &global_cache)
        .current_dir(&source);
    if let Some(zig_target) = zig_target {
        command.arg(format!("-Dtarget={zig_target}"));
    }
    // Zig has no jobserver client: take what Cargo's jobserver can spare now
    // and bound Zig's concurrency to it, so a build slot's other compilers
    // keep their share of the CPUs.
    let jobserver = unsafe { jobserver::Client::from_env() };
    let tokens: Vec<_> = jobserver
        .iter()
        .flat_map(|client| {
            std::iter::from_fn(move || client.try_acquire().ok().flatten())
                .take(available_parallelism().saturating_sub(1))
        })
        .collect();
    if jobserver.is_some() {
        command.arg(format!("-j{}", tokens.len() + 1));
    }
    eprintln!(
        "building libghostty-vt {} with Zig {} ({})",
        release.version, zig.version, zig.exe
    );
    run(&mut command, "zig build libghostty-vt");
    drop(tokens);

    let library = staging_path.join("lib").join("libghostty-vt.a");
    assert!(
        library.is_file(),
        "zig build did not install {}",
        library.display()
    );
    assert!(
        staging_path.join("include/ghostty/vt.h").is_file(),
        "zig build did not install the headers"
    );
    // Keep only what Cargo links and the headers the bindings came from.
    for entry in read_dir(&staging_path.join("lib")) {
        if entry.file_name() != "libghostty-vt.a" {
            remove(&entry.path());
        }
    }
    remove(&staging_path.join("share"));
    File::create(staging_path.join("complete")).expect("mark the build complete");
    // An incomplete build of this key goes aside whole before it is replaced,
    // so a kill mid-removal leaves a staging leftover, never a partial build.
    if fs::symlink_metadata(build).is_ok() {
        let replaced = build.with_extension("staging-replaced");
        remove(&replaced);
        rename(build, &replaced);
        remove(&replaced);
    }
    rename(&staging.keep(), build);
}

/// Returns a verified release archive, downloading it into the cache when no
/// archive directory provides it.
fn archive(archives: &Path, name: &str, hash: &str) -> PathBuf {
    let path = archives.join(name);
    if archive_override().is_some() {
        // A directory someone else provides: check it, but never change it.
        assert!(
            path.is_file(),
            "GHOSTTY_VT_ARCHIVE_DIR does not contain {name}"
        );
        let actual = sha256_file(&path);
        assert!(
            actual == hash,
            "{} has SHA-256 {actual}, but upstream/SHA256SUMS lists {hash}",
            path.display()
        );
        return path;
    }
    create_dir(archives);
    // One download of an archive at a time; the others wait and reuse it.
    let lock = lock_file(&archives.join(format!("{name}.lock")));
    lock.lock()
        .unwrap_or_else(|error| panic!("lock {}: {error}", archives.display()));
    // Earlier scripts named their downloads by process and took no lock, so
    // one may still be writing its file: remove only those long untouched.
    let earlier = format!("{name}.partial-");
    for entry in read_dir(archives) {
        let abandoned = entry
            .file_name()
            .to_str()
            .is_some_and(|file| file.starts_with(&earlier))
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| {
                    SystemTime::now()
                        .duration_since(modified)
                        .unwrap_or_default()
                        > ABANDONED
                });
        if abandoned {
            remove(&entry.path());
        }
    }
    if path.is_file() {
        let actual = sha256_file(&path);
        if actual == hash {
            return path;
        }
        // Only a verified archive is ever renamed into place, so this one was
        // altered afterwards; fetch it again rather than fail on every build.
        eprintln!(
            "{} has SHA-256 {actual}, not {hash}; downloading it again",
            path.display()
        );
        remove(&path);
    }
    assert!(
        env::var("CARGO_NET_OFFLINE").as_deref() != Ok("true"),
        "{name} is not in {} and Cargo is offline; download it from {RELEASES}/ \
         or set GHOSTTY_VT_ARCHIVE_DIR",
        archives.display()
    );
    let release = release();
    let partial = Scratch::new(archives.join(format!("{name}.partial")));
    eprintln!("downloading {name}");
    run_or(
        Command::new("curl")
            .args([
                "--proto",
                "=https",
                "--tlsv1.2",
                "--fail",
                "--location",
                "--silent",
            ])
            .args(["--show-error", "--retry", "3", "--output"])
            .arg(partial.path())
            .arg(format!("{RELEASES}/{}/{name}", release.version)),
        &format!("download {name}"),
        &format!(
            "; download it from {RELEASES}/ into a directory and set GHOSTTY_VT_ARCHIVE_DIR to it"
        ),
    );
    let actual = sha256_file(partial.path());
    assert!(
        actual == hash,
        "downloaded {name} has SHA-256 {actual}, but upstream/SHA256SUMS lists {hash}"
    );
    rename(&partial.keep(), &path);
    path
}

fn archive_dir(cache: &Path, version: &str) -> PathBuf {
    archive_override().unwrap_or_else(|| cache.join("archives").join(version))
}

fn archive_override() -> Option<PathBuf> {
    env::var_os("GHOSTTY_VT_ARCHIVE_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
}

fn cache_dir(out_dir: &Path) -> PathBuf {
    if let Some(dir) = env::var_os("GHOSTTY_VT_CACHE_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from);
    let base = if cfg!(target_os = "macos") {
        home.map(|home| home.join("Library/Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .filter(|dir| Path::new(dir).is_absolute())
            .map(PathBuf::from)
            .or_else(|| home.map(|home| home.join(".cache")))
    };
    match base {
        Some(base) => base.join("cagents").join("ghostty-vt"),
        None => out_dir.join("ghostty-vt-cache"),
    }
}

/// Removes other cached builds nobody has used for a while, builds a killed
/// removal left incomplete, and what killed builds of other keys left staged.
fn prune(builds: &Path, keep: &str) {
    for entry in read_dir(builds) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        // Earlier scripts named staging directories by process.
        let (key, staged) = match name.split_once('.') {
            Some((key, suffix)) if suffix.starts_with("staging") => (key, true),
            Some(_) => continue,
            None => (name, false),
        };
        if key == keep || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        // A key whose lock is held is being built or copied. Holding it here
        // keeps that key's next build waiting until the removal is done, and
        // the build is judged again under the lock, as it may just have been
        // used.
        let Ok(lock) = File::open(builds.join(format!("{key}.lock"))) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        let path = entry.path();
        // Pruning is housekeeping: a failure is reported, and never fails the
        // build that has already succeeded.
        let pruned = if staged {
            try_remove(&path)
        } else if !complete(&path) || stale(&path) {
            // Out of its key's name first: a removal killed halfway then
            // leaves a staging directory, never a build that looks complete.
            let doomed = path.with_extension("staging");
            try_remove(&doomed)
                .and_then(|()| fs::rename(&path, &doomed))
                .and_then(|()| try_remove(&doomed))
        } else {
            Ok(())
        };
        if let Err(error) = pruned {
            println!("cargo:warning=could not prune {}: {error}", path.display());
        }
    }
}

/// Whether a cached build is whole: marked complete, with what Cargo links.
fn complete(build: &Path) -> bool {
    build.join("complete").is_file()
        && build.join("lib/libghostty-vt.a").is_file()
        && build.join("include/ghostty/vt.h").is_file()
}

/// Whether a cached build has gone unused for the cache's lifetime.
fn stale(build: &Path) -> bool {
    fs::metadata(build.join("complete"))
        .and_then(|meta| meta.modified())
        .is_ok_and(|used| {
            SystemTime::now().duration_since(used).unwrap_or_default() > CACHE_LIFETIME
        })
}

fn optimize() -> &'static str {
    match env::var("GHOSTTY_VT_OPTIMIZE").as_deref() {
        // One optimized build serves every profile, as releases ship it.
        Err(_) | Ok("") => "ReleaseFast",
        Ok("Debug") => "Debug",
        Ok("ReleaseSafe") => "ReleaseSafe",
        Ok("ReleaseFast") => "ReleaseFast",
        Ok("ReleaseSmall") => "ReleaseSmall",
        Ok(other) => panic!(
            "GHOSTTY_VT_OPTIMIZE must be Debug, ReleaseSafe, ReleaseFast or ReleaseSmall, not {other:?}"
        ),
    }
}

/// The Zig that builds the library, as it reports itself: a version manager's
/// shim on PATH resolves to the installation it runs. The build runs that
/// executable rather than the shim: a shim resolves its version from the
/// working directory, and the build's working directory is the unpacked
/// release under the target directory, where the shim may fail or pick
/// another Zig.
struct Zig {
    version: String,
    exe: String,
    lib_dir: String,
}

impl Zig {
    fn locate(command: OsString) -> Self {
        let output = Command::new(&command)
            .arg("env")
            .output()
            .unwrap_or_else(|error| {
                panic!(
                    "libghostty-vt needs Zig ({error}); run `mise run setup`, or install the Zig \
                 version mise.toml pins and put it on PATH"
                )
            });
        assert!(
            output.status.success(),
            "zig env failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report = String::from_utf8(output.stdout).expect("zig env is UTF-8");
        let field = |name| {
            env_field(&report, name)
                .unwrap_or_else(|| panic!("zig env does not report {name}:\n{report}"))
        };
        Self {
            version: field("version"),
            exe: field("zig_exe"),
            lib_dir: field("lib_dir"),
        }
    }
}

/// Reads a string field of `zig env`, which prints ZON (`.name = "value",`)
/// since Zig 0.15 and JSON (`"name": "value",`) before it.
fn env_field(report: &str, name: &str) -> Option<String> {
    let rest = report.lines().find_map(|line| {
        let line = line.trim_start();
        line.strip_prefix(&format!(".{name} = \""))
            .or_else(|| line.strip_prefix(&format!("\"{name}\": \"")))
    })?;
    let mut value = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '"' => return Some(value),
            '\\' => value.push(match chars.next()? {
                'n' => '\n',
                't' => '\t',
                escaped => escaped,
            }),
            other => value.push(other),
        }
    }
}

fn zig_target(target: &str) -> &'static str {
    match target {
        "x86_64-unknown-linux-gnu" => "x86_64-linux-gnu",
        "x86_64-unknown-linux-musl" => "x86_64-linux-musl",
        "aarch64-unknown-linux-gnu" => "aarch64-linux-gnu",
        "aarch64-unknown-linux-musl" => "aarch64-linux-musl",
        "aarch64-apple-darwin" => "aarch64-macos",
        "x86_64-apple-darwin" => "x86_64-macos",
        other => panic!("no libghostty-vt build for {other}; set GHOSTTY_VT_SYSTEM to link one"),
    }
}

fn available_parallelism() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

fn emit_include(paths: &[PathBuf]) {
    let joined = env::join_paths(paths).expect("join include paths");
    println!("cargo:include={}", joined.to_string_lossy());
}

fn sha256_file(path: &Path) -> String {
    let mut file =
        File::open(path).unwrap_or_else(|error| panic!("open {}: {error}", path.display()));
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    }
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn copy_tree(from: &Path, to: &Path) {
    create_dir(to);
    for entry in read_dir(from) {
        let target = to.join(entry.file_name());
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap_or_else(|error| {
                panic!(
                    "copy {} to {}: {error}",
                    entry.path().display(),
                    target.display()
                )
            });
        }
    }
}

fn read_dir(dir: &Path) -> Vec<fs::DirEntry> {
    fs::read_dir(dir)
        .and_then(Iterator::collect)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
}

/// A path a step writes before renaming it into place. Dropping it before
/// [`Scratch::keep`], as a panic does, removes whatever the step left there.
struct Scratch(Option<PathBuf>);

impl Scratch {
    /// Clears the path, which an earlier, killed build may have left.
    fn new(path: PathBuf) -> Self {
        remove(&path);
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("a kept scratch path")
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().expect("a kept scratch path")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Dropped while a panic unwinds, so report rather than panic again;
        // the next build of this key, or the next prune, removes it.
        if let Some(path) = self.0.take()
            && let Err(error) = try_remove(&path)
        {
            eprintln!("could not remove {}: {error}", path.display());
        }
    }
}

/// Removes a file or directory tree, if there is one.
fn remove(path: &Path) {
    try_remove(path).unwrap_or_else(|error| panic!("remove {}: {error}", path.display()));
}

fn try_remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Opens a lock file, creating it, without truncating one another process
/// may hold.
fn lock_file(path: &Path) -> File {
    File::options()
        .create(true)
        .write(true)
        .truncate(false)
        .open(path)
        .unwrap_or_else(|error| panic!("open the lock {}: {error}", path.display()))
}

fn rename(from: &Path, to: &Path) {
    fs::rename(from, to)
        .unwrap_or_else(|error| panic!("move {} to {}: {error}", from.display(), to.display()));
}

fn create_dir(dir: &Path) {
    fs::create_dir_all(dir).unwrap_or_else(|error| panic!("create {}: {error}", dir.display()));
}

fn run(command: &mut Command, context: &str) {
    run_or(command, context, "");
}

fn run_or(command: &mut Command, context: &str, advice: &str) {
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("{context}: {error}{advice}"));
    assert!(status.success(), "{context} failed with {status}{advice}");
}
