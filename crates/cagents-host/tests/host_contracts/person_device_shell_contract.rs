#![cfg(target_os = "linux")]

//! `--device`, from a shell the person opened in a cagents terminal: what
//! they type reaches the device as theirs, as from a terminal outside
//! cagents. An agent CLI started in that shell, or a process that left its
//! process tree, is a session's, which needs a link that allows agents.
use crate::{
    cli,
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment},
};
use std::{
    fs, io,
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const ABSENT: &str = "00000000-0000-4000-8000-000000000001";
const UNLINKED: &str = "is not linked to this computer";
const NOT_ALLOWED: &str = "are not allowed to use fixture";

/// Runs the commands as the person, as an agent CLI they start, and as a
/// process that daemonized itself out of the terminal's process tree.
const UNLINKED_PROBE: &str = r#"
export out="$1" cagents="$2" PATH="$3"
/bin/sh -c '. "$out/commands.sh"' person
"$out/bin/claude" -c '. "$out/commands.sh"' agent
setsid -f /bin/sh -c '. "$out/commands.sh"' detached
"#;

/// The person links the device without allowing agents, and an agent tries.
const LINKED_PROBE: &str = r#"
export out="$1" cagents="$2" PATH="$3"
"$cagents" --json device link fixture >"$out/link.reply" 2>&1 </dev/null
echo $? >"$out/link.status"
"$out/bin/claude" -c '"$cagents" --json device allow-agents fixture >"$out/allow.reply" 2>&1 </dev/null
echo $? >"$out/allow.status"
. "$out/commands.sh"' linked-agent
"#;

fn fixture() -> PrivateHostFixture {
    PrivateHostFixture::new_unstarted(Options {
        daemon_environment: PrivateEnvironment {
            inherit_authority: false,
            adopted_path: true,
            ..DEFAULT_CLI_ENVIRONMENT
        },
        cli_environment: PrivateEnvironment {
            inherit_authority: false,
            ..DEFAULT_CLI_ENVIRONMENT
        },
        readiness_timeout: Duration::from_secs(30),
        command_timeout: Duration::from_secs(30),
        close_timeout: Duration::from_secs(20),
    })
}

fn write_script(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A runtime directory whose daemon socket leads to `device`'s daemon by way
/// of this process, as `sshd` stands between a device's daemon and whoever
/// connects: a bridge run straight from the terminal under test would show
/// that daemon the terminal's process tree.
fn login_runtime(device: &PrivateHostFixture) -> PathBuf {
    let runtime = device.root.path().join("login");
    fs::create_dir(&runtime).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
    let directory = runtime.join(cagents::instance::RUNTIME_SUBDIRECTORY);
    cagents::secure_file::prepare_private_directory(&directory).unwrap();
    let listener =
        UnixListener::bind(directory.join(cagents::terminal_ipc::SOCKET_FILE_NAME)).unwrap();
    let daemon = device.socket_path();
    thread::spawn(move || {
        for near in listener.incoming() {
            let (Ok(near), Ok(far)) = (near, UnixStream::connect(&daemon)) else {
                continue;
            };
            let back = (far.try_clone().unwrap(), near.try_clone().unwrap());
            for (mut from, mut to) in [(near, far), back] {
                thread::spawn(move || {
                    let _ = io::copy(&mut from, &mut to);
                    let _ = to.shutdown(Shutdown::Write);
                });
            }
        }
    });
    runtime
}

/// Saves `device` on `computer` as `fixture`, reached by an `ssh` that runs
/// the command here, in the device's directories.
fn save_device(computer: &PrivateHostFixture, device: &PrivateHostFixture) {
    let root = computer.root.path();
    let config = root.join("config").join(cagents::instance::STORAGE_NAME);
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("devices.json"),
        serde_json::json!({ "devices": [{
            "name": "fixture",
            "host": "fixture-host",
            "executable": cli::cagents(),
        }] })
        .to_string(),
    )
    .unwrap();
    write_script(
        &root.join("bin/ssh"),
        &format!(
            r#"#!/bin/sh
if [ "$1" = -G ]; then echo 'controlmaster auto'; exit 0; fi
for command do :; done
export XDG_RUNTIME_DIR='{login}' HOME='{device}/home' XDG_DATA_HOME='{device}/data'
export XDG_CONFIG_HOME='{device}/config' XDG_CACHE_HOME='{device}/cache'
export CAGENTS_NO_START=1
exec /bin/sh -c "$command"
"#,
            login = login_runtime(device).display(),
            device = device.root.path().display(),
        ),
    );
}

#[test]
fn a_device_takes_what_the_person_types_as_theirs_but_not_an_agents_command() {
    let mut device = fixture();
    device.init_project("main", true);
    device.start_daemon();
    let mut computer = fixture();
    save_device(&computer, &device);
    let root = computer.root.path().to_owned();
    let out = root.join("probe");
    fs::create_dir_all(out.join("bin")).unwrap();
    // A shell that goes by an agent CLI's name.
    fs::copy("/bin/sh", out.join("bin/claude")).unwrap();
    fs::set_permissions(out.join("bin/claude"), fs::Permissions::from_mode(0o755)).unwrap();

    let project = device.root.path().join("project");
    let project = project.display();
    // Each command, and whether the person's succeeds: the others name
    // something the device doesn't have, or have nothing to show.
    let commands: Vec<(String, bool)> = [
        ("sessions --all", true),
        ("agent list", true),
        ("automation list", true),
        ("command list", true),
        ("account list", true),
        ("chat capacity", true),
        ("terminal spawn -- /bin/sh", true),
        ("candidates list", false),
        ("work list", false),
        ("usage", false),
        ("resume --list", false),
        ("browser list", false),
    ]
    .map(|(command, succeeds)| (command.to_owned(), succeeds))
    .into_iter()
    .chain([
        (format!("project open '{project}'"), true),
        (format!("project order '{project}' --first"), false),
        (
            format!("channel spawn --repository '{project}' --title Probe"),
            true,
        ),
        (format!("project close '{project}' --yes"), true),
        (format!("terminal write {ABSENT} text"), false),
        (format!("terminal close {ABSENT}"), false),
        (format!("channel move {ABSENT} --to {ABSENT}"), false),
        (format!("channel rename Name --channel {ABSENT}"), false),
        (format!("channel order --channel {ABSENT} --first"), false),
        (format!("channel close {ABSENT}"), false),
        (format!("pane rename Name --pane {ABSENT}"), false),
        (format!("transcript {ABSENT}"), false),
        (format!("resume {ABSENT}"), false),
        (format!("compact {ABSENT}"), false),
    ])
    .collect();
    let mut script = String::new();
    for (index, (command, _)) in commands.iter().enumerate() {
        script.push_str(&format!(
            "\"$cagents\" --json --device fixture {command} >\"$out/$0.{index}.reply\" 2>&1 </dev/null\necho $? >\"$out/$0.{index}.status\"\n"
        ));
    }
    script.push_str(": >\"$out/$0.done\"\n");
    fs::write(out.join("commands.sh"), script).unwrap();
    fs::write(out.join("unlinked.sh"), UNLINKED_PROBE).unwrap();
    fs::write(out.join("linked.sh"), LINKED_PROBE).unwrap();
    computer.start_daemon();

    // The person opens a shell and types each probe into it.
    let opened = computer.cli(&["terminal", "spawn", "--", "/bin/sh"]);
    let id = opened["terminal"]["session"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("a spawned terminal's ID: {opened}"));
    let type_probe = |name: &str| {
        let line = format!(
            "/bin/sh '{out}/{name}' '{out}' '{cagents}' '{root}/bin:/usr/bin:/bin'\n",
            out = out.display(),
            cagents = cli::cagents().display(),
            root = root.display(),
        );
        computer.cli(&["terminal", "write", id, &line]);
    };
    let wait_for = |case: &str| {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !out.join(format!("{case}.done")).exists() {
            assert!(Instant::now() < deadline, "{case} never finished");
            thread::sleep(Duration::from_millis(50));
        }
    };
    let result = |case: &str| -> (i32, String) {
        let read = |kind: &str| fs::read_to_string(out.join(format!("{case}.{kind}"))).unwrap();
        (read("status").trim().parse().unwrap(), read("reply"))
    };
    let refused = |case: &str, refusal: &str| {
        for (index, (command, _)) in commands.iter().enumerate() {
            let (status, reply) = result(&format!("{case}.{index}"));
            assert_ne!(status, 0, "{case} ran `{command}`: {reply}");
            assert!(
                reply.contains("permission_denied") && reply.contains(refusal),
                "{case}, `{command}`: {reply}"
            );
        }
    };

    type_probe("unlinked.sh");
    for case in ["person", "agent", "detached"] {
        wait_for(case);
    }
    for (index, (command, succeeds)) in commands.iter().enumerate() {
        let (status, reply) = result(&format!("person.{index}"));
        assert!(
            !reply.contains("permission_denied") && !reply.contains(UNLINKED),
            "the person was refused `{command}`: {reply}"
        );
        if *succeeds {
            assert_eq!(status, 0, "the person's `{command}`: {reply}");
        }
    }
    refused("agent", UNLINKED);
    refused("detached", UNLINKED);

    type_probe("linked.sh");
    wait_for("linked-agent");
    let (status, reply) = result("link");
    assert_eq!(status, 0, "the person links the device: {reply}");
    let (status, reply) = result("allow");
    assert_ne!(status, 0, "an agent allowed itself the device: {reply}");
    assert!(reply.contains("permission_denied"), "{reply}");
    refused("linked-agent", NOT_ALLOWED);
}
