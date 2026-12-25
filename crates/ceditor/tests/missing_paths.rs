use std::{os::unix::fs::PermissionsExt, process::Command};

/// Nothing named exists, so the command fails before it looks for an open
/// window or a display, neither of which this run has.
#[test]
fn a_launch_naming_only_missing_paths_fails_and_names_each() {
    let home = tempfile::tempdir().unwrap();
    let runtime = home.path().join("runtime");
    std::fs::create_dir(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ceditor"))
        .args(["raedme.md", "notes/today.md:3"])
        .current_dir(home.path())
        .env_clear()
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", &runtime)
        .output()
        .unwrap();
    let told = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{told}");
    assert!(told.contains("raedme.md doesn't exist.\n"), "{told}");
    assert!(told.contains("The folder notes doesn't exist.\n"), "{told}");
}
