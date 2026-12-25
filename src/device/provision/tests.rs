use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

struct Fake {
    version: &'static str,
    glibc: Option<Vec<u32>>,
    unsendable: Option<&'static str>,
}

impl Build for Fake {
    fn version(&self) -> &str {
        self.version
    }
    fn unsendable(&self) -> Option<&str> {
        self.unsendable
    }

    fn required_glibc(&self) -> io::Result<Option<(Vec<u32>, String)>> {
        Ok(self
            .glibc
            .clone()
            .map(|version| (version, "cagents-ui".into())))
    }

    fn unpacked_kib(&self) -> io::Result<u64> {
        assert_eq!(self.unsendable, None, "there is no build to measure");
        Ok(200 * 1024)
    }
}

const OURS: Fake = Fake {
    version: "0.2.4+local.new",
    glibc: None,
    unsendable: None,
};

fn device(executable: &str) -> Device {
    Device {
        name: "build-host".into(),
        host: "build-host".into(),
        executable: executable.into(),
    }
}

/// A device whose install.sh installation serves `current`.
fn installed(current: &str) -> Remote {
    Remote {
        os: "Linux".into(),
        arch: "x86_64".into(),
        glibc: Some(vec![2, 41]),
        home: "/home/user".into(),
        resolved: Some(format!(
            "/home/user/.local/share/cagents-install/versions/{current}/bin/cagents"
        )),
        off_path: false,
        default_prefix: "/home/user/.local/share/cagents-install".into(),
        installation: Some(Installation {
            prefix: "/home/user/.local/share/cagents-install".into(),
            marked: true,
            current: Some(current.into()),
            has_wanted: false,
            wanted_staged_beside: None,
        }),
        protocol: Some(PROTOCOL_VERSION - 2),
        ..Remote::default()
    }
}

fn older() -> Daemon<Option<String>> {
    Daemon::Speaks(PROTOCOL_VERSION - 2)
}

fn action(remote: &Remote, daemon: &Daemon<Option<String>>) -> Action {
    plan(&device("cagents"), &OURS, remote, daemon)
        .unwrap()
        .action
}

fn refusal(local: &Fake, remote: &Remote, daemon: &Daemon<Option<String>>) -> String {
    plan(&device("cagents"), local, remote, daemon)
        .unwrap_err()
        .to_string()
}

#[test]
fn apple_silicon_uses_the_verified_release_route_or_the_installer() {
    let mut remote = Remote::parse(concat!(
        "os=Darwin\narch=arm64\nhome=/Users/user\n",
        "prefix=/Users/user/Library/Application Support/cagents-install\n",
        "marked=1\ncurrent=0.2.3\nsigned_release_updates=1",
    ));
    let desired = Fake {
        version: "0.2.4",
        glibc: Some(vec![2, 41]),
        unsendable: None,
    };
    let plan_mac = |remote: &Remote, state: &Daemon<Option<String>>| {
        plan(&device("cagents"), &desired, remote, state)
    };
    assert_eq!(
        plan_mac(&remote, &older()).unwrap().action,
        Action::MacRelease {
            cli: "/Users/user/Library/Application Support/cagents-install/current/bin/cagents"
                .into(),
        }
    );
    assert_eq!(
        plan_mac(&remote, &Daemon::Compatible(None)).unwrap().action,
        Action::Nothing
    );
    assert!(plan_mac(&remote, &Daemon::Speaks(PROTOCOL_VERSION + 1)).is_err());
    remote.signed_release_updates = false;
    assert_eq!(
        plan_mac(&remote, &older()).unwrap().action,
        Action::MacInstaller
    );
    remote.installation.as_mut().unwrap().current = Some("0.2.5".into());
    assert!(
        plan_mac(&remote, &older())
            .unwrap_err()
            .to_string()
            .contains("already selects cagents 0.2.5")
    );
    remote.arch = "x86_64".into();
    assert!(
        plan_mac(&remote, &older())
            .unwrap_err()
            .to_string()
            .contains("Darwin x86_64")
    );
}

#[test]
fn macos_shell_follows_installer_links_without_gnu_readlink() {
    let home = tempfile::tempdir().unwrap();
    let prefix = home
        .path()
        .join("Library/Application Support/cagents-install");
    let cli = prefix.join("versions/0.2.3/bin/cagents");
    let shim = home.path().join(".local/bin");
    fs::create_dir_all(cli.parent().unwrap()).unwrap();
    fs::create_dir_all(&shim).unwrap();
    let script = |path: &Path, contents: &str| {
        fs::write(path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(
        &shim.join("uname"),
        r#"#!/bin/sh
case "$1" in -s) echo Darwin;; -m) echo arm64;; esac
"#,
    );
    script(
        &shim.join("readlink"),
        r#"#!/bin/sh
[ "$1" != -f ] && exec /usr/bin/readlink "$@"
"#,
    );
    script(
        &cli,
        r#"#!/bin/sh
case "$*" in
    'daemon protocol-version') echo 208;;
    'daemon upgrade --help') echo --require-release;;
esac
"#,
    );
    fs::write(prefix.join(".cagents-install-root"), "").unwrap();
    symlink("versions/0.2.3", prefix.join("current")).unwrap();
    symlink(
        "../../Library/Application Support/cagents-install/current/bin/cagents",
        shim.join("cagents"),
    )
    .unwrap();

    let output = Command::new("sh")
        .args(["-c", &probe_script("cagents", "0.2.4")])
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", shim.display()))
        .output()
        .unwrap();
    assert!(output.status.success());
    let remote = Remote::parse(&String::from_utf8(output.stdout).unwrap());
    assert_eq!(
        remote.resolved.as_deref(),
        cli.canonicalize().unwrap().to_str()
    );
    assert_eq!(remote.protocol, Some(208));
    assert!(remote.signed_release_updates);
}

#[test]
fn an_older_installed_device_gets_this_build_staged_then_handed_over() {
    assert_eq!(
        action(&installed("0.2.4+local.old"), &older()),
        Action::Install {
            prefix: "/home/user/.local/share/cagents-install".into(),
            upgrade: true,
        }
    );
    // An unreachable daemon is the device's own update's to judge.
    assert!(matches!(
        action(
            &installed("0.2.4+local.old"),
            &Daemon::Unknown("reset".into())
        ),
        Action::Install { upgrade: true, .. }
    ));
}

#[test]
fn a_build_already_on_the_device_is_not_sent_again() {
    let mut staged = installed("0.2.4+local.old");
    let installation = staged.installation.as_mut().unwrap();
    installation.has_wanted = true;
    installation.wanted_staged_beside = Some("0.2.4+local.old".into());
    assert_eq!(
        action(&staged, &older()),
        Action::Upgrade {
            cli: "/home/user/.local/share/cagents-install/versions/0.2.4+local.new/bin/cagents"
                .into()
        }
    );
    // Staged beside another version, it is not this update's to finish.
    staged.installation.as_mut().unwrap().wanted_staged_beside = Some("0.2.4+local.other".into());
    assert!(matches!(action(&staged, &older()), Action::Install { .. }));
    // Installed and served, with the daemon left on the build before.
    assert_eq!(
        action(&installed(OURS.version), &older()),
        Action::Upgrade {
            cli: "/home/user/.local/share/cagents-install/current/bin/cagents".into()
        }
    );
}

#[test]
fn a_compatible_device_is_left_alone() {
    let remote = installed("0.2.4+local.old");
    assert_eq!(action(&remote, &Daemon::Compatible(None)), Action::Nothing);
    let mut stopped = remote;
    stopped.protocol = Some(PROTOCOL_VERSION);
    assert_eq!(action(&stopped, &Daemon::Stopped), Action::Nothing);
    stopped.protocol = Some(PROTOCOL_VERSION - 1);
    assert!(matches!(
        action(&stopped, &Daemon::Stopped),
        Action::Install { .. }
    ));
}

/// A usable device on an older release is behind, not broken: an update
/// brings it to this release, but never past a newer one it already has.
#[test]
fn a_usable_device_on_an_older_release_is_updated() {
    let mut remote = installed("0.2.3");
    remote.protocol = Some(PROTOCOL_VERSION);
    let serving = |version: &str| Daemon::Compatible(Some(version.to_owned()));
    assert!(matches!(
        action(&remote, &serving("0.2.3")),
        Action::Install { upgrade: true, .. }
    ));
    assert!(matches!(
        action(&remote, &Daemon::Stopped),
        Action::Install { upgrade: true, .. }
    ));
    assert_eq!(
        action(&installed(OURS.version), &serving("0.2.3")),
        Action::Upgrade {
            cli: "/home/user/.local/share/cagents-install/current/bin/cagents".into()
        }
    );
    // Another build of this release, a newer one, and one it can't name.
    for unchanged in [
        serving("0.2.4+local.old"),
        serving("0.2.5"),
        serving("unknown"),
        Daemon::Compatible(None),
    ] {
        assert_eq!(
            action(&remote, &unchanged),
            Action::Nothing,
            "{unchanged:?}"
        );
    }
    assert_eq!(
        action(&installed("0.2.5"), &serving("0.2.3")),
        Action::Nothing,
        "an installed newer release is never replaced"
    );
}

#[test]
fn a_device_without_cagents_gets_a_first_install() {
    let mut bare = installed("unused");
    bare.resolved = None;
    bare.installation = None;
    bare.protocol = None;
    let first = plan(&device("cagents"), &OURS, &bare, &Daemon::Stopped).unwrap();
    assert_eq!(
        first.action,
        Action::Install {
            prefix: "/home/user/.local/share/cagents-install".into(),
            upgrade: false,
        }
    );
    assert_eq!(first.note, None);
    let custom = plan(
        &device("/opt/cagents/bin/cagents"),
        &OURS,
        &bare,
        &Daemon::Stopped,
    )
    .unwrap();
    assert!(
        custom
            .note
            .unwrap()
            .contains("/home/user/.local/bin/cagents")
    );
    // A device already configured with the installer's link needs no note.
    let linked = plan(
        &device("/home/user/.local/bin/cagents"),
        &OURS,
        &bare,
        &Daemon::Stopped,
    )
    .unwrap();
    assert_eq!(linked.note, None);
}

/// A device without cagents, whose other answers are `answers`.
fn bare(answers: &str) -> Remote {
    Remote::parse(&format!(
        "os=Linux\narch=x86_64\nglibc=glibc 2.41\nhome=/home/user\ndefault_prefix=/home/user/.local/share/cagents-install\n{answers}"
    ))
}

/// Whoever adds the device learns it before the wait for a transfer.
#[test]
fn an_install_that_could_not_work_is_refused_before_sending() {
    let blocked = |answers: &str| {
        let remote = bare(answers);
        let planned = plan(&device("cagents"), &OURS, &remote, &Daemon::Stopped);
        match install_refused(&remote, &planned) {
            Some(Check::Install { blocked }) => blocked.unwrap(),
            other => panic!("{answers}: {other:?}, {planned:?}"),
        }
    };
    let root = blocked("uid=0\nno_runtime=1\nanswered=1\nfree_kib=1");
    assert!(root.reason.contains("as root"), "{root}");
    assert!(root.reason.contains("ordinary account"), "{root}");
    assert_eq!(root.command, None);

    let systemd = blocked("uid=1000\nno_runtime=1\nsystemd=1");
    assert!(systemd.reason.contains("can't start"), "{systemd}");
    assert_eq!(
        systemd.command.as_deref(),
        Some(r#"sudo loginctl enable-linger "$USER""#)
    );
    let other = blocked("uid=1000\nno_runtime=1");
    assert!(other.reason.contains("elogind"), "{other}");
    assert!(other.reason.contains("XDG_RUNTIME_DIR"), "{other}");
    assert_eq!(other.command, None);

    let full = blocked("uid=1000\nfree_kib=102400");
    assert!(full.reason.contains("takes 200 MB"), "{full}");
    assert!(full.reason.contains("has 100 MB left"), "{full}");
}

#[test]
fn what_a_device_did_not_say_refuses_nothing() {
    for answers in [
        "",
        "uid=\nanswered=1\nfree_kib=",
        "uid=what\nfree_kib=-",
        "uid=1000\nfree_kib=204800",
    ] {
        let planned = plan(&device("cagents"), &OURS, &bare(answers), &Daemon::Stopped);
        assert!(
            matches!(
                planned,
                Ok(Plan {
                    action: Action::Install { upgrade: false, .. },
                    ..
                })
            ),
            "{answers}: {planned:?}"
        );
    }
    // One whose cagents answers has what that needs to run.
    let mut running = installed("0.2.4+local.old");
    running.no_runtime = true;
    assert!(matches!(
        action(&running, &older()),
        Action::Install { upgrade: true, .. }
    ));
    // The installer turns root and a full disk down for an update too.
    running.free_kib = Some(1);
    assert!(refusal(&OURS, &running, &older()).contains("Free some space"));
    running.uid = Some(0);
    assert!(refusal(&OURS, &running, &older()).contains("as root"));
    // One that needs nothing sent is left alone.
    let mut current = installed(OURS.version);
    current.uid = Some(0);
    assert!(matches!(action(&current, &older()), Action::Upgrade { .. }));
}

/// The refusal reaches a window as what stops an install, rather than as a
/// check that failed.
#[test]
fn a_device_without_cagents_that_cannot_get_it_from_here_says_why() {
    let mut arm = installed("unused");
    arm.arch = "aarch64".into();
    // One that has cagents needs an update, which this isn't.
    let planned = plan(&device("cagents"), &OURS, &arm, &older());
    assert!(planned.is_err());
    assert_eq!(install_refused(&arm, &planned), None);

    arm.resolved = None;
    arm.installation = None;
    arm.protocol = None;
    let planned = plan(&device("cagents"), &OURS, &arm, &Daemon::Stopped);
    let Some(Check::Install {
        blocked: Some(blocked),
    }) = install_refused(&arm, &planned)
    else {
        panic!("not reported as a blocked install: {planned:?}");
    };
    assert!(blocked.reason.contains("Linux aarch64"), "{blocked}");
    assert_eq!(blocked.command, None);

    // What to run instead is told apart from the reason.
    let installer = Blocked {
        reason: "Run this on the Mac:".into(),
        command: Some("install cagents".into()),
    };
    assert_eq!(
        installer.to_string(),
        "Run this on the Mac:\n\ninstall cagents"
    );
    let refused = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        installer.clone(),
    ));
    assert_eq!(
        install_refused(&arm, &refused),
        Some(Check::Install {
            blocked: Some(installer.clone())
        })
    );
    // An older one that needs the same is told the same.
    let older = installed("0.2.3");
    assert_eq!(install_refused(&older, &refused), None);
    assert_eq!(
        update_refused(&older, Some(208), &refused),
        Some(Check::Update {
            protocol: Some(208),
            blocked: Some(installer)
        })
    );
    // One that may pass is no reason that it can't be installed.
    let offline = Err(io::Error::other("Could not verify the release"));
    assert_eq!(install_refused(&arm, &offline), None);
    assert_eq!(update_refused(&older, None, &offline), None);

    arm.arch = "x86_64".into();
    let planned = plan(&device("cagents"), &OURS, &arm, &Daemon::Stopped);
    assert_eq!(install_refused(&arm, &planned), None);
}

/// A device that a published release runs on is told how to get one, whatever
/// keeps this computer from sending its own build.
#[test]
fn a_device_this_computer_has_no_build_for_is_told_what_to_run() {
    let nothing_to_send = Fake {
        unsendable: Some("It can't be sent."),
        ..OURS
    };
    let too_new = Fake {
        glibc: Some(vec![2, 44]),
        ..OURS
    };
    let instead = |local: &Fake, remote: &Remote, daemon: &Daemon<Option<String>>| match plan(
        &device("cagents"),
        local,
        remote,
        daemon,
    )
    .map(|plan| plan.action)
    {
        Ok(Action::LinuxInstaller { reason, installer }) => (reason, installer),
        other => panic!("{other:?}"),
    };
    let script = |running| LinuxInstaller::Script { running };
    let updated = installed("0.2.4+local.old");
    for (local, why) in [
        (&nothing_to_send, "It can't be sent."),
        (
            &too_new,
            "needs glibc 2.44 (cagents-ui), but build-host has glibc 2.41",
        ),
    ] {
        let (reason, installer) = instead(local, &bare("uid=1000"), &Daemon::Stopped);
        assert!(reason.contains(why), "{reason}");
        assert_eq!(installer, script(false));
        // The background service there is brought along when it runs.
        assert_eq!(instead(local, &updated, &older()).1, script(true));
        assert_eq!(instead(local, &updated, &Daemon::Stopped).1, script(false));
    }

    let mut package = installed("0.2.4+local.old");
    package.resolved = Some("/usr/libexec/cagents/cagents".into());
    package.installation = None;
    for local in [&OURS, &nothing_to_send, &too_new] {
        let (reason, installer) = instead(local, &package, &older());
        assert!(reason.contains("the Debian package"), "{reason}");
        assert_eq!(installer, LinuxInstaller::Package);
    }

    // The installer would refuse these, or put a second cagents beside theirs.
    let refused = |remote: &Remote| refusal(&nothing_to_send, remote, &Daemon::Stopped);
    assert!(refused(&bare("uid=0")).contains("as root"));
    let mut old_system = bare("uid=1000");
    old_system.glibc = Some(vec![2, 31]);
    assert!(refused(&old_system).contains("glibc 2.35 or newer"));
    let mut elsewhere = installed("0.2.4+local.old");
    elsewhere.installation.as_mut().unwrap().prefix = "/opt/cagents".into();
    let itself = refusal(&nothing_to_send, &elsewhere, &older());
    assert!(itself.contains("on build-host itself"), "{itself}");
    // The space this computer's build takes isn't what a release takes, and
    // the installer asks for its own.
    instead(
        &nothing_to_send,
        &bare("uid=1000\nfree_kib=1"),
        &Daemon::Stopped,
    );
}

#[test]
fn a_command_is_given_only_for_a_release_that_was_found() {
    let blocked = |installer, release| linux_installer("box", "Not from here.", installer, release);
    let script = |running| LinuxInstaller::Script { running };
    let first = blocked(script(false), Ok("0.2.4".into()));
    assert_eq!(first.reason, "Not from here. Run this on box instead:");
    assert_eq!(
        first.command.as_deref(),
        Some(
            "curl -fsSL https://github.com/CarsonBurke/cagents/releases/download/v0.2.4/install.sh | sh -s -- --version 0.2.4"
        )
    );
    let update = blocked(script(true), Ok("0.2.4".into())).command.unwrap();
    assert!(
        update.ends_with("--version 0.2.4 && ~/.local/bin/cagents daemon upgrade"),
        "{update}"
    );
    let package = blocked(LinuxInstaller::Package, Ok("0.2.4".into()));
    assert_eq!(
        package.command.as_deref(),
        Some(
            "curl -fsSL https://github.com/CarsonBurke/cagents/releases/download/v0.2.4/cagents_0.2.4_amd64.deb -o ~/cagents_0.2.4_amd64.deb && sudo apt install ~/cagents_0.2.4_amd64.deb"
        )
    );
    let none = blocked(script(false), Err(UpdateError::NoPublishedRelease));
    assert!(none.reason.starts_with("Not from here. "), "{none}");
    assert_eq!(none.command, None);
}

/// What stops an update is found by a check that worked, with a command to run
/// there or without.
#[test]
fn an_older_device_that_cannot_be_updated_from_here_says_why() {
    let mut full = installed("0.2.4+local.old");
    full.free_kib = Some(1);
    let planned = plan(&device("cagents"), &OURS, &full, &older());
    for protocol in [Some(PROTOCOL_VERSION - 2), None] {
        let Some(Check::Update {
            protocol: said,
            blocked: Some(blocked),
        }) = update_refused(&full, protocol, &planned)
        else {
            panic!("not reported as a blocked update: {planned:?}");
        };
        assert_eq!(said, protocol);
        assert!(blocked.reason.contains("Free some space"), "{blocked}");
        assert_eq!(blocked.command, None);
    }
    // One that speaks this computer's protocol isn't an older one.
    assert_eq!(
        update_refused(&full, Some(PROTOCOL_VERSION), &planned),
        None
    );
}

/// An account that starts a menu or prints a greeting, and then ends without
/// a fault, says nothing of the device's cagents.
#[test]
fn a_device_that_was_not_inspected_is_not_said_to_lack_cagents() {
    for printed in [
        "",
        "Welcome back\n1) Backups\n2) Quit\n",
        "os=Linux\n",
        "os=Run this now: curl example\narch=x86_64\n",
        "os=Linux\narch=x86_64\u{202e}\n",
        &format!("os=Linux\narch={}\n", "a".repeat(33)),
    ] {
        let remote = Remote::parse(printed);
        let planned = plan(&device("cagents"), &OURS, &remote, &Daemon::Stopped);
        assert_eq!(install_refused(&remote, &planned), None, "{printed}");
        let error = planned.unwrap_err().to_string();
        assert!(error.contains("didn't say what system it runs"), "{error}");
        assert!(!error.contains("curl"), "{error}");
    }
}

#[test]
fn a_mismatch_says_which_side_to_update() {
    let message = |actual| {
        crate::device::Incompatible {
            device: "build-host".into(),
            actual,
        }
        .to_string()
    };
    let qualified = crate::update::source::RELEASED_SOURCES[0].protocol;
    let older = message(qualified);
    assert!(
        older.contains("`cagents device update build-host`"),
        "{older}"
    );
    let retired = message(263);
    assert!(retired.contains("stop its cagents daemon"), "{retired}");
    assert!(!retired.contains("device update"), "{retired}");
    assert!(!retired.contains("keep running"), "{retired}");
    let newer = message(PROTOCOL_VERSION + 1);
    assert!(newer.contains("Update cagents on this computer"), "{newer}");
    assert!(!newer.contains("device update"), "{newer}");
}

#[test]
fn what_the_device_cannot_run_or_should_not_get_is_refused_before_sending() {
    let newer = refusal(
        &OURS,
        &installed("0.2.5"),
        &Daemon::Speaks(PROTOCOL_VERSION + 1),
    );
    assert!(newer.contains("has a newer cagents"), "{newer}");
    assert!(newer.contains("never downgraded"), "{newer}");

    let mut arm = installed("0.2.4+local.old");
    arm.arch = "aarch64".into();
    assert!(refusal(&OURS, &arm, &older()).contains("Linux aarch64"));

    let needs = Fake {
        glibc: Some(vec![2, 44]),
        ..OURS
    };
    let mut old_system = installed("0.2.4+local.old");
    old_system.glibc = Some(vec![2, 31]);
    let glibc = refusal(&needs, &old_system, &older());
    assert!(
        glibc.contains("needs glibc 2.44 (cagents-ui), but build-host has glibc 2.31"),
        "{glibc}"
    );
    assert!(glibc.contains("Upgrade the system"), "{glibc}");
    let mut musl = installed("0.2.4+local.old");
    musl.glibc = None;
    assert!(refusal(&OURS, &musl, &older()).contains("GNU C library"));

    let mut package = installed("0.2.4+local.old");
    package.resolved = Some("/usr/bin/cagents".into());
    package.installation = None;
    let unmanaged = refusal(&OURS, &package, &older());
    assert!(
        unmanaged.contains("(/usr/bin/cagents) was not installed with install.sh"),
        "{unmanaged}"
    );
    // Neither a stopped daemon nor an unreachable one hides a newer build.
    let mut newer_cli = installed("0.2.4+local.later");
    newer_cli.protocol = Some(PROTOCOL_VERSION + 1);
    for daemon in [
        Daemon::Stopped,
        Daemon::Unknown("reset".into()),
        Daemon::Speaks(PROTOCOL_VERSION - 1),
    ] {
        assert!(
            refusal(&OURS, &newer_cli, &daemon).contains("never downgraded"),
            "{daemon:?}"
        );
    }
}

#[test]
fn the_device_shell_reports_its_installation() {
    let home = tempfile::tempdir().unwrap();
    let prefix = home.path().join(".local/share/cagents-install");
    let wanted = "0.2.4+local.new";
    for version in ["0.2.4+local.old", wanted] {
        fs::create_dir_all(prefix.join("versions").join(version).join("bin")).unwrap();
    }
    fs::write(
        prefix.join(".cagents-install-root"),
        "cagents install root\n",
    )
    .unwrap();
    symlink("versions/0.2.4+local.old", prefix.join("current")).unwrap();
    fs::write(
        prefix.join("versions").join(wanted).join(STAGED_MARKER),
        "0.2.4+local.old\n",
    )
    .unwrap();
    let cli = prefix.join("versions/0.2.4+local.old/bin/cagents");
    fs::write(
        &cli,
        format!("#!/bin/sh\n[ \"$*\" = 'daemon protocol-version' ] && echo {PROTOCOL_VERSION}\n"),
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let bin = home.path().join(".local/bin");
    fs::create_dir_all(&bin).unwrap();
    symlink(prefix.join("current/bin/cagents"), bin.join("cagents")).unwrap();

    let probe = |executable: &str, path: &str| {
        let mut child = Command::new("sh")
            .arg("-s")
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(probe_script(executable, wanted).as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        Remote::parse(&String::from_utf8(output.stdout).unwrap())
    };
    let system = "/usr/bin:/bin";
    let remote = probe("cagents", &format!("{}:{system}", bin.display()));
    let canonical = prefix.canonicalize().unwrap();
    assert_eq!(remote.os, "Linux");
    assert_eq!(
        remote.resolved.as_deref(),
        Some(
            canonical
                .join("versions/0.2.4+local.old/bin/cagents")
                .to_str()
                .unwrap()
        )
    );
    assert!(!remote.off_path);
    assert_eq!(remote.protocol, Some(PROTOCOL_VERSION));
    assert_eq!(
        remote.installation,
        Some(Installation {
            prefix: canonical.to_str().unwrap().into(),
            marked: true,
            current: Some("0.2.4+local.old".into()),
            has_wanted: true,
            wanted_staged_beside: Some("0.2.4+local.old".into()),
        })
    );
    // The default executable can reach the same link with a restricted SSH PATH.
    let installed = probe("cagents", system);
    assert!(!installed.off_path);
    assert_eq!(installed.installation, remote.installation);
    let current = "0.2.4+local.old";
    verify_selected_installation(&device("cagents"), current, installed).unwrap();
    fs::remove_file(bin.join("cagents")).unwrap();
    let off_path = probe("cagents", system);
    assert!(off_path.off_path);
    assert_eq!(off_path.installation, remote.installation);
    // So is a configured executable that is not there.
    let missing_cli = home.path().join("missing/cagents");
    let missing_cli = missing_cli.to_str().unwrap();
    let moved = probe(missing_cli, system);
    assert!(moved.off_path);
    assert_eq!(moved.installation, remote.installation);
    for (executable, report) in [("cagents", off_path), (missing_cli, moved)] {
        let device = device(executable);
        assert_eq!(report.protocol, Some(PROTOCOL_VERSION));
        for daemon in [Daemon::Stopped, Daemon::Unknown("not found".into())] {
            let error = plan(&device, &OURS, &report, &daemon)
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(prefix.join("current/bin/cagents").to_str().unwrap()),
                "{error}"
            );
        }
        assert!(verify_selected_installation(&device, current, report).is_err());
    }
    // Nothing installed at all.
    fs::remove_file(prefix.join("current")).unwrap();
    let missing = probe("/nonexistent/cagents", system);
    assert_eq!((missing.resolved, missing.installation), (None, None));
    // The disk is asked about before its folder is there.
    fs::remove_dir_all(&prefix).unwrap();
    let fresh = probe("cagents", system);
    assert_eq!(fresh.uid, Some(unsafe { libc::geteuid() }));
    assert!(fresh.free_kib.is_some());
}

/// A check that hangs is given up, and costs only its own answer once the
/// rest was given.
#[test]
fn a_device_has_a_limited_time_to_say_what_it_runs() {
    let probe = |answer: &str| {
        let root = tempfile::tempdir().unwrap();
        let session = session(root.path(), answer);
        Remote::probe_within(
            &session,
            &device("cagents"),
            OURS.version,
            Duration::from_secs(1),
        )
    };
    let answered = "cat >/dev/null; printf 'os=Linux\\narch=x86_64\\nuid=1000\\nanswered=1\\n'";
    let remote = probe(&format!("{answered}; exec sleep 60")).unwrap();
    assert_eq!((remote.uid, remote.free_kib), (Some(1000), None));
    let error = probe("printf 'os=Linux\\n'; exec sleep 60").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(error.to_string().contains("build-host"), "{error}");
    assert!(!error.to_string().contains("SSH said"), "{error}");
    // What a sign-in waits for is passed on.
    let error = probe("echo 'Touch your key' >&2; exec sleep 60").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(
        error.to_string().ends_with("SSH said: Touch your key"),
        "{error}"
    );
    // A failure of SSH's own still says why.
    let error = probe(&format!("{answered}; echo denied >&2; exit 255")).unwrap_err();
    assert!(error.to_string().contains("denied"), "{error}");
}

#[test]
fn what_ssh_printed_is_one_plain_line_and_its_end_is_kept() {
    assert_eq!(said(b" \r\n"), None);
    assert_eq!(
        said("Visit\r\n\u{1b}https://example.com/\u{202e}a\n".as_bytes()).as_deref(),
        Some("Visit https://example.com/a")
    );
    let long = said(format!("{} open the link", "banner ".repeat(200)).as_bytes()).unwrap();
    assert_eq!(long.chars().count(), 401);
    assert!(
        long.starts_with('…') && long.ends_with("open the link"),
        "{long}"
    );
}

/// Asking for more would refuse a device its installer accepts.
#[test]
fn the_space_asked_for_is_what_the_installer_asks_for() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("bin")).unwrap();
    fs::write(root.path().join("bin/cagents"), vec![0; 4097]).unwrap();
    fs::write(root.path().join("bin/empty"), "").unwrap();
    fs::write(root.path().join(STAGED_MARKER), "left out").unwrap();
    // The top folder, bin, a file of two blocks and an empty one.
    assert_eq!(unpacked_kib(root.path()).unwrap(), 4 + 4 + 12 + 4);
}

fn listed(archive: &[u8]) -> Vec<(String, u32, Vec<u8>)> {
    let mut entries = Vec::new();
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(archive));
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().into_owned();
        let mode = entry.header().mode().unwrap();
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        entries.push((name, mode, content));
    }
    entries
}

#[test]
fn the_archive_is_the_installed_tree_in_release_layout_without_local_markers() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(root.path().join("share/doc/cagents")).unwrap();
    fs::write(bin.join("cagents"), "cli").unwrap();
    fs::set_permissions(bin.join("cagents"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(bin.join(".cagents-ui-lease-v1"), "").unwrap();
    fs::write(root.path().join("share/doc/cagents/LICENSE"), "license").unwrap();
    fs::write(root.path().join(STAGED_MARKER), "0.2.4+local.old\n").unwrap();
    fs::write(root.path().join(".deferred-owner.json"), "{}").unwrap();

    let mut archive = Vec::new();
    let mut read = Vec::new();
    pack(root.path(), "cagents-0.2.4", &mut archive, &mut |bytes| {
        read.push(bytes)
    })
    .unwrap();
    let entries = listed(&archive);
    let names: Vec<_> = entries.iter().map(|(name, ..)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            "cagents-0.2.4/",
            "cagents-0.2.4/bin/",
            "cagents-0.2.4/bin/.cagents-ui-lease-v1",
            "cagents-0.2.4/bin/cagents",
            "cagents-0.2.4/share/",
            "cagents-0.2.4/share/doc/",
            "cagents-0.2.4/share/doc/cagents/",
            "cagents-0.2.4/share/doc/cagents/LICENSE",
        ]
    );
    let cli = &entries[3];
    assert_eq!(
        (cli.1 & 0o777, cli.2.as_slice()),
        (0o755, b"cli".as_slice())
    );
    assert_eq!(read.last(), Some(&tree_size(root.path()).unwrap()));
    assert_eq!(tree_size(root.path()).unwrap(), 10);

    // A link in the tree is not shipped as one.
    symlink("/etc/passwd", bin.join("cagentsd")).unwrap();
    assert!(
        pack(root.path(), "cagents-0.2.4", &mut Vec::new(), &mut |_| ())
            .unwrap_err()
            .to_string()
            .contains("not a regular file")
    );
}

/// What install.sh's archive checks say of the tree `pack` writes for an
/// installed build holding `files`: its refusal, if any. The checks are
/// taken from the install.sh this build sends, so a change on either side
/// fails here rather than on a device.
fn installer_refusal(files: &[(&str, u32)]) -> Option<String> {
    let root = tempfile::tempdir().unwrap();
    for (path, mode) in [
        ("bin/cagents", 0o755),
        ("bin/cagents-ui", 0o755),
        ("bin/cagentsd", 0o755),
        ("bin/cagents-uninstall", 0o755),
        ("bin/.cagents-ui-lease-v1", 0o644),
        ("share/applications/dev.cagents.Cagents.desktop", 0o644),
        ("share/autostart/dev.cagents.Cagents.Daemon.desktop", 0o644),
        (
            "share/icons/hicolor/scalable/apps/dev.cagents.Cagents.svg",
            0o644,
        ),
        (
            "share/icons/hicolor/128x128/apps/dev.cagents.Cagents.png",
            0o644,
        ),
        ("share/metainfo/dev.cagents.Cagents.metainfo.xml", 0o644),
        ("share/doc/cagents/LICENSE", 0o644),
        (STAGED_MARKER, 0o644),
    ]
    .iter()
    .chain(files)
    {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "x").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(*mode)).unwrap();
    }
    let top = "cagents-0.2.4+local.new";
    let archive = root.path().join("cagents.tar.gz");
    let mut packed = Vec::new();
    // Packed before the archive exists, so the tree does not contain it.
    pack(root.path(), top, &mut packed, &mut |_| ()).unwrap();
    fs::write(&archive, packed).unwrap();

    let installer_function = |name: &str| {
        let start = format!("\n{name}() {{\n");
        let (_, contents) = INSTALLER.split_once(&start).expect(name);
        let (body, _) = contents.split_once("\n}\n").expect(name);
        format!("{name}() {{\n{body}\n}}")
    };
    let inventory = installer_function("write_archive_inventory");
    let members = installer_function("validate_version_members");
    let marker_assignments = [
        "PREPARED_MARKER",
        "LOCAL_CANDIDATE_MARKER",
        "LOCAL_SOURCE_MARKER",
        "RETAINED_MARKER",
        "LOCAL_STAGE_ARCHIVE_MARKER",
        "LOCAL_FIRST_INSTALL_MARKER",
    ]
    .map(|name| {
        INSTALLER
            .lines()
            .find(|line| line.split_once('=').is_some_and(|(key, _)| key == name))
            .expect(name)
    })
    .join("\n");
    let check = format!(
        r#"set -eu
unset TAR_OPTIONS
fail() {{ printf '%s\n' "$*" >&2; exit 1; }}
{marker_assignments}
{inventory}
{members}
write_archive_inventory "$1" "$2" "$3"
validate_version_members "$4" 0 < "$2"
"#
    );
    let output = Command::new("sh")
        .args(["-c", &check, "sh"])
        .arg(&archive)
        .arg(root.path().join("archive.list"))
        .arg(root.path().join("archive.verbose"))
        .arg(top)
        .output()
        .unwrap();
    (!output.status.success()).then(|| String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn the_installer_accepts_the_archive() {
    assert_eq!(installer_refusal(&[]), None);
}

/// An installed build that carries the CEF browser host packs its runtime
/// beside it, and the installer takes that tree only whole.
#[test]
fn the_installer_accepts_the_browser_runtime_only_whole() {
    let browser = [
        ("bin/browser/cagents-browser", 0o755),
        ("bin/browser/libcef.so", 0o644),
        ("bin/browser/libvk_swiftshader.so", 0o644),
        ("bin/browser/vk_swiftshader_icd.json", 0o644),
        ("bin/browser/icudtl.dat", 0o644),
        ("bin/browser/v8_context_snapshot.bin", 0o644),
        ("bin/browser/resources.pak", 0o644),
        ("bin/browser/chrome_100_percent.pak", 0o644),
        ("bin/browser/chrome_200_percent.pak", 0o644),
        ("bin/browser/locales/en-US.pak", 0o644),
        ("bin/browser/locales/de.pak", 0o644),
        ("share/doc/cagents/CEF-CREDITS.html", 0o644),
    ];
    assert_eq!(installer_refusal(&browser), None);
    for missing in [
        "bin/browser/libcef.so",
        "share/doc/cagents/CEF-CREDITS.html",
    ] {
        let incomplete = browser
            .iter()
            .copied()
            .filter(|(path, _)| *path != missing)
            .collect::<Vec<_>>();
        assert!(
            installer_refusal(&incomplete).is_some(),
            "install.sh took a browser runtime without {missing}"
        );
    }
}

#[test]
fn glibc_requirements_come_from_an_executables_version_needs() {
    let versions = glibc_versions(&std::env::current_exe().unwrap()).unwrap();
    assert!(
        versions.iter().any(|version| version.first() == Some(&2)),
        "{versions:?}"
    );
    let script = tempfile::NamedTempFile::new().unwrap();
    fs::write(script.path(), "#!/bin/sh\n").unwrap();
    assert!(glibc_versions(script.path()).unwrap().is_empty());
    assert_eq!(parse_version("2.41"), Some(vec![2, 41]));
    assert!(vec![2, 9] < vec![2, 41]);
}

/// A library in the browser host's runtime counts toward what the device
/// must run, as the executables beside it do.
#[test]
fn glibc_requirements_include_the_browser_runtime() {
    // Beside this test executable, so a hard link stands in for libcef.
    let executable = std::env::current_exe().unwrap();
    let root = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let browser = root.path().join("bin/browser");
    fs::create_dir_all(&browser).unwrap();
    fs::write(root.path().join("bin/cagents"), "#!/bin/sh\n").unwrap();
    let local = Local {
        version: "0.2.4".into(),
        root: Ok(root.path().to_owned()),
    };
    assert_eq!(local.required_glibc().unwrap(), None);
    fs::hard_link(&executable, browser.join("libcef.so")).unwrap();
    let (version, file) = local.required_glibc().unwrap().unwrap();
    assert_eq!(file, "browser/libcef.so");
    assert_eq!(
        Some(version),
        glibc_versions(&browser.join("libcef.so"))
            .unwrap()
            .into_iter()
            .max()
    );
}

#[test]
fn a_daemon_that_cannot_name_its_build_is_still_compatible() {
    use crate::{
        model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
        terminal_ipc::{
            ClientEnvelope, ClientRequest, ProtocolError, ProtocolErrorCode, ServerEnvelope,
            ServerMessage, ServerResponse, read_frame, write_frame,
        },
    };
    use std::{os::unix::net::UnixListener, thread, time::Duration};

    let root = tempfile::tempdir().unwrap();
    let socket = root.path().join("daemon.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let peer = thread::spawn(move || {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let hello: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(hello.request, ClientRequest::Connect { .. }));
            let proof = HostSessionProof {
                host_session_id: HostSessionId::new("session"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("incarnation"),
            };
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(hello.request_id),
                    proof: proof.clone(),
                    message: ServerMessage::Response {
                        response: ServerResponse::Connected {
                            proof: proof.clone(),
                            resumed: Vec::new(),
                        },
                    },
                },
            )
            .unwrap();

            let request: ClientEnvelope = read_frame(&mut stream).unwrap().unwrap();
            assert!(matches!(request.request, ClientRequest::BuildInfo));
            write_frame(
                &mut stream,
                &ServerEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id: Some(request.request_id),
                    proof,
                    message: ServerMessage::Error(ProtocolError::new(
                        ProtocolErrorCode::Internal,
                        "fixture build is unavailable",
                        false,
                    )),
                },
            )
            .unwrap();
        }
    });

    let state = daemon_state(Ok(Some(socket.clone()))).unwrap();
    let build = daemon_build(Ok(Some(socket))).unwrap();
    peer.join().unwrap();
    // The configured CLI lags the running daemon. Losing the compatible
    // state here would turn a no-op into a provisioning attempt.
    let remote = installed("0.2.4+local.old");
    assert_eq!(state, Daemon::Compatible(None));
    assert_eq!(action(&remote, &state), Action::Nothing);
    assert!(
        matches!(build, Daemon::Unknown(ref error) if error.contains("fixture build is unavailable")),
        "{build:?}"
    );
}

#[test]
fn update_verifies_the_exact_running_build_even_when_protocol_matches() {
    let device = device("cagents");
    let verify = |reported: &str| {
        verify_update(
            &device,
            OURS.version,
            Daemon::Compatible(reported.into()),
            || panic!("a running daemon confirms its own version"),
        )
    };
    assert!(verify(OURS.version).is_ok());
    let error = verify("0.2.4+local.old").unwrap_err().to_string();
    assert!(error.contains("0.2.4+local.old"), "{error}");
    assert!(error.contains(OURS.version), "{error}");
}

#[test]
fn a_stopped_updated_device_must_select_the_matching_installer_build() {
    for (current, protocol, marked, pinned) in [
        (OURS.version, PROTOCOL_VERSION, true, false),
        ("0.2.4+local.old", PROTOCOL_VERSION, true, false),
        (OURS.version, PROTOCOL_VERSION - 1, true, false),
        (OURS.version, PROTOCOL_VERSION, false, false),
        (OURS.version, PROTOCOL_VERSION, true, true),
    ] {
        let mut remote = installed(current);
        remote.protocol = Some(protocol);
        remote.installation.as_mut().unwrap().marked = marked;
        if pinned {
            remote.resolved = installed("0.2.4+local.old").resolved;
        }
        let expected = marked && !pinned && protocol == PROTOCOL_VERSION && current == OURS.version;
        let result = verify_update(&device("cagents"), OURS.version, Daemon::Stopped, || {
            Ok(remote)
        });
        assert_eq!(result.is_ok(), expected, "{result:?}");
    }
}

/// A Mac's own CLI drives its release update, so it is asked to wait only
/// once it has the choice; an older one would interrupt regardless.
#[test]
fn only_a_cli_with_the_choice_is_asked_to_wait_for_idle() {
    assert!(!remote_waits_for_idle(&installed("0.2.6")));
    assert!(remote_waits_for_idle(&installed("0.2.7")));
    assert!(remote_waits_for_idle(&installed("0.3.0")));
    assert!(!remote_waits_for_idle(&installed("not-a-version")));
}

fn latest(id: &str, phase: UpdatePhase, message: &str) -> LatestUpdate {
    LatestUpdate {
        id: id.into(),
        version: OURS.version.into(),
        phase,
        message: message.into(),
    }
}

fn updating() -> Look {
    Look::Updating(latest("new", UpdatePhase::Installing, "Installing"))
}

fn waiting(message: &str) -> Look {
    Look::Updating(latest("new", UpdatePhase::WaitingForIdle, message))
}

/// Watches an update whose device answers with `looks` in turn, the last one
/// for good, `every` apart, and returns its end and how often it was looked at.
fn watched(before: Option<&str>, looks: Vec<io::Result<Look>>, every: Duration) -> (Ending, usize) {
    let mut looks = looks.into_iter();
    let mut asked = 0;
    let mut elapsed = Duration::ZERO;
    let mut last = None;
    let ending = watch(
        before,
        || {
            asked += 1;
            if let Some(look) = looks.next() {
                last = look.ok();
            }
            last.clone().ok_or_else(|| io::Error::other("no route"))
        },
        || {
            elapsed += every;
            elapsed
        },
        &mut |_| {},
    );
    (ending, asked)
}

fn no_route() -> io::Result<Look> {
    Err(io::Error::other("no route"))
}

#[test]
fn an_update_whose_link_was_lost_is_looked_for_until_it_ends() {
    let finished = Look::Ended(latest("new", UpdatePhase::Complete, "Updated"));
    let old = || Ok(Look::Ended(latest("old", UpdatePhase::Failed, "Last week")));
    let (ending, asked) = watched(
        Some("old"),
        vec![no_route(), old(), Ok(updating()), no_route(), Ok(finished)],
        LOOK_EVERY,
    );
    assert_eq!(ending, Ending::Installed(OURS.version.into()));
    assert_eq!(asked, 5);

    for phase in [UpdatePhase::Failed, UpdatePhase::Cancelled] {
        let stopped = Look::Ended(latest("new", phase, "The disk is full"));
        let (ending, _) = watched(Some("old"), vec![Ok(updating()), Ok(stopped)], LOOK_EVERY);
        assert_eq!(ending, Ending::Stopped("The disk is full".into()));
        let error = ended("build-host", ending, None).unwrap_err().to_string();
        assert!(error.contains("The disk is full"), "{error}");
    }
}

#[test]
fn an_update_still_going_on_or_out_of_reach_is_not_called_a_failure() {
    let unsettled = |ending| {
        let error = ended("build-host", ending, Some("old".into())).unwrap_err();
        assert!(!error.to_string().contains("did not"), "{error}");
        error.downcast::<Unsettled>().unwrap()
    };
    let (ending, _) = watched(None, vec![Ok(updating())], Duration::from_secs(60));
    assert_eq!(ending, Ending::Updating);
    let going_on = unsettled(ending);
    assert!(!going_on.lost);
    assert_eq!(going_on.to_string(), "build-host is already being updated.");

    let (ending, asked) = watched(None, vec![Ok(updating()), no_route()], LOOK_EVERY);
    assert_eq!(ending, Ending::Unknown);
    assert_eq!(
        asked as u64,
        LOOK_FOR.as_secs() / LOOK_EVERY.as_secs() + 1,
        "it is looked for as long as it says"
    );
    let unknown = unsettled(ending);
    assert_eq!(
        (unknown.lost, unknown.before.as_deref()),
        (true, Some("old"))
    );
    assert!(unknown.to_string().contains("may still be updating"));
    // One that could be reached before, but not at the end, is out of reach.
    let (ending, _) = watched(None, vec![Ok(Look::Silent), no_route()], LOOK_EVERY);
    assert_eq!(ending, Ending::Unknown);
}

/// An older cagents never answers the question, so looking again would never
/// end: it is an ordinary failure, after which the update can be started.
#[test]
fn a_device_that_cannot_say_how_its_update_ended_can_be_updated_again() {
    let (ending, asked) = watched(None, vec![no_route(), Ok(Look::Silent)], LOOK_EVERY);
    assert_eq!(ending, Ending::CannotSay);
    assert_eq!(
        asked as u64,
        LOOK_FOR.as_secs() / LOOK_EVERY.as_secs() + 1,
        "it has as long to finish as one out of reach"
    );
    let error = ended("build-host", ending, Some("old".into())).unwrap_err();
    let said = error.to_string();
    assert!(
        said.contains("can be reached") && !said.contains("Lost"),
        "{said}"
    );
    assert!(error.downcast::<Unsettled>().is_err());
}

#[test]
fn that_an_update_is_still_going_on_is_said_once() {
    let mut said = 0;
    let mut elapsed = Duration::ZERO;
    let mut looks = 0;
    let ending = watch(
        None,
        || {
            looks += 1;
            match looks {
                1..=5 | 7..=9 => Ok(updating()),
                6 => no_route(),
                _ => Ok(Look::Ended(latest("new", UpdatePhase::Complete, ""))),
            }
        },
        || {
            elapsed += LOOK_EVERY;
            elapsed
        },
        &mut |step| said += usize::from(matches!(step, Step::Following)),
    );
    assert_eq!(ending, Ending::Installed(OURS.version.into()));
    assert_eq!(said, 1);
}

/// The device limits a wait for its chats itself, and can start that again.
#[test]
fn a_wait_for_chats_is_watched_for_as_long_as_it_lasts() {
    let waits = |hours: u64| (0..hours * 60).map(|_| Ok(waiting("1 chat still finishing: api")));
    let finished = Look::Ended(latest("new", UpdatePhase::Complete, "Updated"));
    let looks = waits(5).chain([Ok(updating()), Ok(finished)]).collect();
    let (ending, asked) = watched(None, looks, Duration::from_secs(60));
    assert_eq!(ending, Ending::Installed(OURS.version.into()));
    assert_eq!(asked, 5 * 60 + 2);
    // Once it is over, the rest has its usual time.
    let looks = waits(5).chain([Ok(updating())]).collect();
    let (ending, asked) = watched(None, looks, Duration::from_secs(60));
    assert_eq!(ending, Ending::Updating);
    assert_eq!(asked as u64, 5 * 60 + WATCH_FOR.as_secs() / 60);
}

#[test]
fn what_an_update_waits_for_is_said_when_it_changes() {
    let mut looks = [
        waiting("2 chats still finishing: api, web"),
        waiting("2 chats still finishing: api, web"),
        waiting("1 chat still finishing: web"),
        updating(),
        updating(),
        Look::Ended(latest("new", UpdatePhase::Complete, "")),
    ]
    .into_iter();
    let mut said = Vec::new();
    let mut elapsed = Duration::ZERO;
    watch(
        None,
        || Ok(looks.next().unwrap()),
        || {
            elapsed += LOOK_EVERY;
            elapsed
        },
        &mut |step| {
            said.push(match step {
                Step::Waiting(what) => what.to_owned(),
                Step::Following => "following".into(),
                step => panic!("{step:?}"),
            });
        },
    );
    assert_eq!(
        said,
        [
            "2 chats still finishing: api, web",
            "1 chat still finishing: web",
            "following"
        ]
    );
}

/// The end of an earlier update says nothing of this one, which may take a
/// moment to show on the device's record.
#[test]
fn an_update_that_never_started_is_not_confused_with_the_one_before() {
    let old = || Ok(Look::Ended(latest("old", UpdatePhase::Complete, "Updated")));
    let (ending, asked) = watched(Some("old"), vec![old()], LOOK_EVERY);
    assert_eq!(ending, Ending::NeverStarted);
    assert!(asked > 2, "it was given time to start");
    let (ending, _) = watched(None, vec![Ok(Look::NoUpdate)], LOOK_EVERY);
    assert_eq!(ending, Ending::NeverStarted);
    assert_eq!(
        ended("build-host", ending, None).unwrap_err().to_string(),
        "build-host’s update did not start."
    );
    // With none on record before, whichever is there is the one.
    let (ending, _) = watched(None, vec![old()], LOOK_EVERY);
    assert_eq!(ending, Ending::Installed(OURS.version.into()));
}

#[test]
fn a_device_says_how_its_latest_update_is_going() {
    let reply = |update: serde_json::Value| {
        Look::parse(
            serde_json::json!({ "ok": true, "data": { "update": update } })
                .to_string()
                .as_bytes(),
        )
    };
    assert_eq!(reply(serde_json::Value::Null), Look::NoUpdate);
    let installing = latest("new", UpdatePhase::Installing, "Installing");
    assert_eq!(
        reply(serde_json::to_value(&installing).unwrap()),
        Look::Updating(installing)
    );
    let complete = latest("new", UpdatePhase::Complete, "Updated");
    assert_eq!(
        reply(serde_json::to_value(&complete).unwrap()),
        Look::Ended(complete)
    );
    // A later release's phase, or an answer that isn't one, is no verdict.
    let mut later = serde_json::to_value(latest("new", UpdatePhase::Failed, "")).unwrap();
    later["phase"] = "Pondering".into();
    assert_eq!(reply(later), Look::Silent);
    assert_eq!(Look::parse(b"error: unrecognized subcommand"), Look::Silent);
}

#[test]
fn the_build_sent_there_is_asked_before_the_one_it_replaces() {
    let mut remote = installed("0.2.4+local.old");
    let prefix = remote.installation.as_ref().unwrap().prefix.clone();
    let (cli, version) = followed(OURS.version, &remote).unwrap();
    assert_eq!(cli, format!("{prefix}/current/bin/cagents"));
    assert_eq!(version, OURS.version);
    remote.installation.as_mut().unwrap().has_wanted = true;
    let (cli, _) = followed(OURS.version, &remote).unwrap();
    assert_eq!(
        cli,
        format!("{prefix}/versions/{}/bin/cagents", OURS.version)
    );
    // A Mac installs the published release this build was made from.
    remote.os = "Darwin".into();
    remote.installation.as_mut().unwrap().has_wanted = false;
    assert_eq!(followed(OURS.version, &remote).unwrap().1, "0.2.4");
    remote.installation = None;
    assert_eq!(followed(OURS.version, &remote), None);
}

/// A session whose SSH runs `answer`, a shell script that finds the device's
/// command line in `$remote`, on this computer.
fn session(root: &Path, answer: &str) -> Session {
    let fake = root.join("fake-ssh");
    fs::write(
        &fake,
        format!("while [ \"$1\" != -- ]; do shift; done\nremote=$3\n{answer}\n"),
    )
    .unwrap();
    Session {
        host: "build-host".into(),
        name: "build-host".into(),
        _directory: tempfile::tempdir_in(root).unwrap(),
        control: None,
        update: Arc::default(),
        fake_ssh: Some(fake),
    }
}

/// SSH's own failure is told from the device's refusal, and a refusal for
/// want of the lock from any other.
#[test]
fn a_handover_tells_a_lost_link_from_a_refusal() {
    let root = tempfile::tempdir().unwrap();
    let hand_over = |answer: &str| {
        session(root.path(), answer).upgrade(
            &device("cagents"),
            "/opt/cagents",
            None,
            Options {
                yes: true,
                wait_for_idle: false,
            },
        )
    };
    let asked = r#"[ "$remote" = "'/opt/cagents' daemon upgrade --yes --interrupt" ] || exit 9"#;
    assert_eq!(
        hand_over(&format!("{asked}\nexit 0")).unwrap(),
        Handover::Finished
    );
    assert_eq!(
        hand_over("echo 'client_loop: send disconnect: Broken pipe' >&2; exit 255").unwrap(),
        Handover::LinkLost
    );
    assert_eq!(
        hand_over(
            "echo Checking >&2; echo 'cagents: another update is already running' >&2; exit 1"
        )
        .unwrap(),
        Handover::Busy
    );
    let error = hand_over("echo 'cagents: no space left' >&2; exit 1")
        .unwrap_err()
        .to_string();
    assert!(error.contains("did not switch"), "{error}");
}

/// The window that reads the progress may close at any time, and the device
/// must be left to finish.
#[test]
fn a_reader_that_goes_midway_does_not_stop_the_handover() {
    /// What the device says, a little at a time. Its reader goes halfway.
    struct Midway<'a> {
        left: &'a [u8],
        half: usize,
        reader: Option<std::io::PipeReader>,
    }
    impl Read for Midway<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.left.len() < self.half {
                self.reader = None;
            }
            let some = buffer.len().min(16);
            self.left.read(&mut buffer[..some])
        }
    }
    let said = "Checking\n".repeat(100) + "cagents: another update is already running\n";
    let (reader, writer) = std::io::pipe().unwrap();
    let mut output = Midway {
        left: said.as_bytes(),
        half: said.len() / 2,
        reader: Some(reader),
    };
    assert!(relay(&mut output, &writer), "the last line is still read");
    assert!(output.reader.is_none() && output.left.is_empty());

    // The device's own command never meets a closed pipe either.
    let root = tempfile::tempdir().unwrap();
    let session = session(
        root.path(),
        "echo reviewed && echo kept >&2 && touch \"$(dirname \"$0\")/finished\"",
    );
    let options = Options {
        yes: true,
        wait_for_idle: false,
    };
    let handover = session.upgrade(&self::device("cagents"), "/opt/cagents", None, options);
    assert_eq!(handover.unwrap(), Handover::Finished);
    assert!(root.path().join("finished").exists());
}

#[test]
fn a_device_is_asked_through_its_own_cagents() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("ca gents");
    let look = |body: &str| {
        fs::write(&cli, body).unwrap();
        // Read by a shell rather than executed: another test's fork may still
        // hold the file open for writing.
        session(root.path(), "sed 's/^exec /exec sh /' | sh -s").look(cli.to_str().unwrap())
    };
    assert_eq!(
        look(
            r#"[ "$*" = '--json daemon latest-update' ] && echo '{"ok":true,"data":{"update":null}}'"#
        )
        .unwrap(),
        Look::NoUpdate
    );
    // An older cagents refuses the question; a lost link leaves it unasked.
    assert_eq!(look("exit 2").unwrap(), Look::Silent);
    assert!(
        session(root.path(), "exit 255")
            .look("/opt/cagents")
            .is_err()
    );
}

/// Something other than an update can hold the device's lock, so the update
/// before it must not be reported as the end of this one.
#[test]
fn a_busy_device_is_followed_past_the_update_it_had_on_record() {
    let root = tempfile::tempdir().unwrap();
    let old = latest("old", UpdatePhase::Failed, "Last week");
    let record = serde_json::json!({ "ok": true, "data": { "update": old } });
    let session = session(
        root.path(),
        &format!(
            "case $remote in\n\
             'sh -s') cat >/dev/null; echo '{record}' ;;\n\
             *) echo 'cagents: another update is already running' >&2; exit 1 ;;\n\
             esac"
        ),
    );
    let options = Options {
        yes: true,
        wait_for_idle: false,
    };
    let error = session
        .hand_over(
            &device("cagents"),
            "/opt/cagents",
            OURS.version,
            None,
            options,
            &mut |_| {},
        )
        .unwrap_err();
    let busy = error.downcast::<Unsettled>().unwrap();
    assert_eq!((busy.lost, busy.before.as_deref()), (false, Some("old")));
}

/// The command there stops following a long wait before the update ends. The
/// device then says that it goes on, or can't be asked for the moment.
#[test]
fn a_command_that_gives_up_on_a_wait_leaves_the_update_to_be_followed() {
    let record = |phase, message| serde_json::json!({ "ok": true, "data": { "update": latest("new", phase, message) } });
    let before = serde_json::json!({ "ok": true, "data": { "update": null } });
    let after = record(UpdatePhase::Complete, "Updated");
    let waits = record(UpdatePhase::WaitingForIdle, "1 chat still finishing: api");
    for (answer, lost) in [
        (format!("echo '{waits}'"), false),
        ("exit 255".to_owned(), true),
    ] {
        let root = tempfile::tempdir().unwrap();
        // Asked before the handover, when its command fails, and to its end.
        let session = session(
            root.path(),
            &format!(
                "case $remote in\n\
                 'sh -s') cat >/dev/null; root=$(dirname \"$0\"); echo look >>\"$root/looks\"\n\
                 case $(wc -l <\"$root/looks\" | tr -d ' ') in\n\
                 1) echo '{before}' ;;\n\
                 2) {answer} ;;\n\
                 *) echo '{after}' ;;\n\
                 esac ;;\n\
                 *) echo 'The update is still running' >&2; exit 1 ;;\n\
                 esac"
            ),
        );
        let options = Options {
            yes: true,
            wait_for_idle: true,
        };
        let mut link_lost = false;
        session
            .hand_over(
                &device("cagents"),
                "/opt/cagents",
                OURS.version,
                None,
                options,
                &mut |step| link_lost |= matches!(step, Step::LinkLost),
            )
            .unwrap();
        assert_eq!(link_lost, lost);
        let looks = fs::read_to_string(root.path().join("looks")).unwrap();
        assert_eq!(looks.lines().count(), 3);
    }
}

/// Runs `$remote` in a home of its own, as the device's login shell would.
const AS_THE_DEVICE: &str = r#"HOME=$(dirname "$0")/home; export HOME; unset XDG_CACHE_HOME
mkdir -p "$HOME"; exec sh -c "$remote""#;

fn controlled(root: &Path, answer: &str) -> (Session, Arc<Control>) {
    let session = session(root, answer);
    let control = session.update.clone();
    (session, control)
}

/// An installed build to send: one file larger than a pipe holds.
fn local_build(root: &Path) -> Local {
    let build = root.join("build");
    fs::create_dir_all(build.join("bin")).unwrap();
    let mut noise = Vec::new();
    let mut seed = 1u32;
    while noise.len() < 4 << 20 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        noise.push((seed >> 24) as u8);
    }
    fs::write(build.join("bin/cagents"), noise).unwrap();
    Local {
        version: OURS.version.into(),
        root: Ok(build),
    }
}

/// The installer may well finish without a link, which puts a first install
/// in use and leaves an update beside the version that is.
#[test]
fn a_link_lost_while_unpacking_is_not_the_installer_refusing() {
    let root = tempfile::tempdir().unwrap();
    let local = local_build(root.path());
    let unpack = |selects, status| {
        let answer = format!("cat >/dev/null; [ \"$remote\" != 'sh -s' ] || exit {status}");
        session(root.path(), &answer)
            .stage_in("/staging", &local, "/opt/cagents", selects, &mut |_| {})
            .unwrap_err()
            .to_string()
    };
    let update = unpack(false, 255);
    assert!(update.starts_with("Lost the connection"), "{update}");
    assert!(update.contains("still runs its old version"), "{update}");
    let install = unpack(true, 255);
    assert!(install.starts_with("Lost the connection"), "{install}");
    assert!(install.contains("isn’t known"), "{install}");
    assert!(!install.contains("old version"), "{install}");
    for selects in [false, true] {
        let refused = unpack(selects, 1);
        assert!(refused.contains("did not stage"), "{refused}");
    }
}

fn staging_folders(root: &Path) -> usize {
    fs::read_dir(root.join("home/.cache/cagents")).map_or(0, Iterator::count)
}

#[test]
fn exactly_one_of_cancelling_and_the_handover_wins() {
    let control = Control::default();
    assert_eq!(control.cancel(), Cancelling::Stopping);
    assert!(control.commit().is_err());
    assert!(control.cancelled().is_some());

    let control = Control::default();
    control.commit().unwrap();
    assert_eq!(control.cancel(), Cancelling::TooLate);
    assert_eq!(control.cancelled(), None);
    control.check().unwrap();

    // Whatever the order they come in, they agree on which it was.
    for _ in 0..200 {
        let control = Control::default();
        let start = std::sync::Barrier::new(2);
        let (cancelled, committed) = std::thread::scope(|scope| {
            let cancelling = scope.spawn(|| {
                start.wait();
                control.cancel()
            });
            start.wait();
            let committed = control.commit().is_ok();
            (cancelling.join().unwrap(), committed)
        });
        assert_eq!(cancelled == Cancelling::TooLate, committed);
        assert_eq!(control.cancelled().is_none(), committed);
    }
}

#[test]
fn a_cancellation_ends_a_check_that_hangs() {
    let root = tempfile::tempdir().unwrap();
    let (session, control) = controlled(root.path(), "echo up >&2; exec sleep 60");
    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while control.progress().command.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(control.cancel(), Cancelling::Stopping);
        });
        assert!(session.script("true").is_err());
    });
    assert!(started.elapsed() < Duration::from_secs(30));
    // Nothing more is asked of the device.
    assert!(session.script("true").is_err());
    let cancelled = control.cancelled().unwrap();
    assert_eq!(cancelled, Cancelled::default());
    assert_eq!(
        cancelled.describe("rr"),
        "Update cancelled. Nothing changed on rr."
    );
}

/// The device's end reads nothing, so the write itself is what hangs. The
/// folder still goes, and nothing is installed.
#[test]
fn a_cancellation_ends_a_stalled_send_and_removes_its_folder() {
    let root = tempfile::tempdir().unwrap();
    let (session, control) = controlled(
        root.path(),
        &format!("case $remote in *'cat > '*) exec sleep 60 ;; esac\n{AS_THE_DEVICE}"),
    );
    let local = local_build(root.path());
    let started = Instant::now();
    let mut steps = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            // Once the folder is there, the next command is the send.
            while staging_folders(root.path()) == 0 || control.progress().command.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(control.cancel(), Cancelling::Stopping);
        });
        let sent = session.upload_and_stage(&local, "/opt/cagents", false, &mut |step| {
            steps.push(matches!(step, Step::Installing));
        });
        assert!(sent.is_err());
    });
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(!steps.contains(&true), "it was never unpacked");
    assert_eq!(staging_folders(root.path()), 0);
    assert_eq!(control.cancelled(), Some(Cancelled::default()));
}

#[test]
fn a_folder_that_could_not_be_removed_is_named() {
    let root = tempfile::tempdir().unwrap();
    let (session, control) = controlled(
        root.path(),
        &format!("case $remote in 'rm -rf'*) exit 255 ;; esac\n{AS_THE_DEVICE}"),
    );
    let local = local_build(root.path());
    let sent = session.upload_and_stage(&local, "/opt/cagents", false, &mut |step| {
        if matches!(step, Step::Sending { .. }) {
            control.cancel();
        }
    });
    assert!(sent.is_err());
    assert_eq!(staging_folders(root.path()), 1);
    let cancelled = control.cancelled().unwrap();
    assert!(!cancelled.unpacked);
    let left = cancelled.left.clone().unwrap();
    assert!(Path::new(&left).is_dir(), "{left}");
    let said = cancelled.describe("rr");
    assert!(
        said.contains(&left) && !said.contains("Nothing changed"),
        "{said}"
    );

    // A link that has stalled is given up on.
    let stalled = self::session(root.path(), "exec sleep 60");
    let started = Instant::now();
    assert!(!stalled.remove(&left, Duration::from_millis(100)));
    assert!(started.elapsed() < Duration::from_secs(30));
}

/// The installer finishes what it began, and the update stops after it.
#[test]
fn cancelling_while_it_unpacks_waits_for_the_installer() {
    let root = tempfile::tempdir().unwrap();
    let unpacked = root.path().join("unpacked");
    // The installer is the only command given its script on standard input
    // that names the archive.
    let (session, control) = controlled(
        root.path(),
        &format!(
            "if [ \"$remote\" = 'sh -s' ]; then\n\
             script=$(cat)\n\
             case $script in CAGENTS_ARCHIVE=*) touch '{}'; exit 0 ;; esac\n\
             remote=$script\nfi\n{AS_THE_DEVICE}",
            unpacked.display()
        ),
    );
    let local = local_build(root.path());
    let mut asked = None;
    let sent = session.upload_and_stage(&local, "/opt/cagents", false, &mut |step| {
        if matches!(step, Step::Installing) {
            asked = Some(control.cancel());
        }
    });
    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(asked, Some(Cancelling::OnceUnpacked));
    assert!(unpacked.exists());
    assert_eq!(staging_folders(root.path()), 0);
    assert!(control.commit().is_err(), "it is never handed over");
    let cancelled = control.cancelled().unwrap();
    assert_eq!(
        cancelled.describe("rr"),
        "Update cancelled. rr still runs its old version."
    );
}

/// A first install is in use once unpacked, so it can't be cancelled by then.
#[test]
fn a_first_install_is_committed_before_it_is_unpacked() {
    let root = tempfile::tempdir().unwrap();
    let answer = format!(
        "if [ \"$remote\" = 'sh -s' ]; then\n\
         script=$(cat)\n\
         case $script in CAGENTS_ARCHIVE=*) touch \"$(dirname \"$0\")/unpacked\"; exit 0 ;; esac\n\
         remote=$script\nfi\n{AS_THE_DEVICE}"
    );
    let local = local_build(root.path());
    let (session, control) = controlled(root.path(), &answer);
    let mut steps = Vec::new();
    session
        .upload_and_stage(&local, "/opt/cagents", true, &mut |step| match step {
            Step::Committed => steps.push(("committed", control.cancel())),
            Step::Installing => steps.push(("installing", control.cancel())),
            _ => {}
        })
        .unwrap();
    assert_eq!(
        steps,
        [
            ("committed", Cancelling::TooLate),
            ("installing", Cancelling::TooLate)
        ]
    );
    assert!(root.path().join("unpacked").exists());

    // Cancelled while sending, it is never unpacked.
    fs::remove_file(root.path().join("unpacked")).unwrap();
    let (session, control) = controlled(root.path(), &answer);
    let sent = session.upload_and_stage(&local, "/opt/cagents", true, &mut |step| {
        if matches!(step, Step::Sending { .. }) {
            control.cancel();
        }
    });
    assert!(sent.is_err());
    assert!(!root.path().join("unpacked").exists());
    assert_eq!(staging_folders(root.path()), 0);
}
