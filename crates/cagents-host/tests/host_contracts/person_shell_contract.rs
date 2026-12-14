//! In a shell the person opened in a cagents terminal, what they type acts
//! as the person, as in a terminal outside cagents; an agent CLI started in
//! that shell, or a process that left its process tree, does not.
use crate::{
    cli,
    host_fixture::{Options, PrivateHostFixture},
    private_cli_capture::{DEFAULT_CLI_ENVIRONMENT, PrivateEnvironment},
};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    thread,
    time::{Duration, Instant},
};

/// Each case starts an agent CLI with nothing asking, as only the person or
/// an agent with nothing asking itself may, and records its reply and status
/// under its own name in the directory the shell is given.
const PROBE: &str = r#"
export out="$1" cagents="$2"
probe='"$cagents" --json terminal spawn -- "$out/bin/claude" --dangerously-skip-permissions >"$out/$0.reply" 2>&1
echo $? >"$out/$0.status.tmp" && mv "$out/$0.status.tmp" "$out/$0.status"'
/bin/sh -c "$probe" person
# An agent CLI the person starts in the shell. Its name is what cagents
# recognises; its unknown option leaves its mode unknown, so it asks.
"$out/bin/claude" -c "$probe" agent
# A process that daemonized itself out of the terminal's process tree.
setsid -f /bin/sh -c "$probe" detached
"#;

#[test]
fn the_persons_shell_acts_for_them_but_an_agent_in_it_does_not() {
    let environment = PrivateEnvironment {
        inherit_authority: false,
        adopted_path: true,
        ..DEFAULT_CLI_ENVIRONMENT
    };
    let mut fixture = PrivateHostFixture::new_unstarted(Options {
        daemon_environment: environment,
        cli_environment: PrivateEnvironment {
            inherit_authority: false,
            ..DEFAULT_CLI_ENVIRONMENT
        },
        readiness_timeout: Duration::from_secs(30),
        command_timeout: Duration::from_secs(30),
        close_timeout: Duration::from_secs(20),
    });
    let root = fixture.root.path().to_owned();
    let out = root.join("probe");
    fs::create_dir_all(out.join("bin")).unwrap();
    // A shell that goes by an agent CLI's name.
    fs::copy("/bin/sh", out.join("bin/claude")).unwrap();
    fs::set_permissions(out.join("bin/claude"), fs::Permissions::from_mode(0o755)).unwrap();
    let probe = out.join("probe.sh");
    fs::write(&probe, PROBE).unwrap();
    fixture.start_daemon();

    let path = |path: &Path| path.to_str().unwrap().to_owned();
    // The person opens a shell and types the probe into it.
    let opened = fixture.cli(&["terminal", "spawn", "--", "/bin/sh"]);
    let id = opened["terminal"]["session"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("a spawned terminal's ID: {opened}"))
        .to_owned();
    fixture.cli(&[
        "terminal",
        "write",
        &id,
        &format!(
            "/bin/sh '{}' '{}' '{}'\n",
            path(&probe),
            path(&out),
            path(cli::cagents())
        ),
    ]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let result = |case: &str| -> (i32, String) {
        loop {
            if let Ok(status) = fs::read_to_string(out.join(format!("{case}.status"))) {
                let reply = fs::read_to_string(out.join(format!("{case}.reply"))).unwrap();
                return (status.trim().parse().unwrap(), reply);
            }
            assert!(Instant::now() < deadline, "{case} never finished");
            thread::sleep(Duration::from_millis(50));
        }
    };

    let (status, reply) = result("person");
    assert_eq!(
        status, 0,
        "the person starts a terminal from their shell: {reply}"
    );
    for case in ["agent", "detached"] {
        let (status, reply) = result(case);
        assert_ne!(status, 0, "{case} started a terminal: {reply}");
        assert!(reply.contains("permission_denied"), "{case}: {reply}");
    }
}
