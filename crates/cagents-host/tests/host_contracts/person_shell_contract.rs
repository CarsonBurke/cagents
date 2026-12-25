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
echo $? >"$out/$0.status.tmp" && mv "$out/$0.status.tmp" "$out/$0.status"
"$cagents" --json mobile notify status >"$out/$0.mobile.reply" 2>&1
echo $? >"$out/$0.mobile.status.tmp" && mv "$out/$0.mobile.status.tmp" "$out/$0.mobile.status"
"$cagents" --json automation decisions >"$out/$0.auto.reply" 2>&1
echo $? >"$out/$0.auto.status.tmp" && mv "$out/$0.auto.status.tmp" "$out/$0.auto.status"
"$cagents" --json command proposals >"$out/$0.cmd.reply" 2>&1
echo $? >"$out/$0.cmd.status.tmp" && mv "$out/$0.cmd.status.tmp" "$out/$0.cmd.status"
"$cagents" --json daemon stop >"$out/$0.stop.reply" 2>&1
echo $? >"$out/$0.stop.status.tmp" && mv "$out/$0.stop.status.tmp" "$out/$0.stop.status"'
/bin/sh -c "$probe" person
CAGENTS_AGENT_TOKEN=1 "$cagents" --json mobile notify status >"$out/legacy.reply" 2>&1
echo $? >"$out/legacy.status.tmp" && mv "$out/legacy.status.tmp" "$out/legacy.status"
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
    // Its output is kept, so that it is still there after a restart.
    let kept = opened["terminal"]["session"]["transcript_path"]
        .as_str()
        .unwrap_or_else(|| panic!("where its output is kept: {opened}"));
    assert_eq!(
        Path::new(kept).file_name().unwrap().to_str().unwrap(),
        format!("{id}.log")
    );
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
    let (mobile_status, mobile_reply) = result("person.mobile");
    assert_eq!(
        mobile_status, 0,
        "the person's shell lifts user-only CLI refusals (#7871): {mobile_reply}"
    );
    let (auto_status, auto_reply) = result("person.auto");
    assert_eq!(
        auto_status, 0,
        "the person's shell can manage automations (#7871): {auto_reply}"
    );
    let (cmd_status, cmd_reply) = result("person.cmd");
    assert_eq!(
        cmd_status, 0,
        "the person's shell can manage saved commands (#7871): {cmd_reply}"
    );
    let (legacy_status, legacy_reply) = result("legacy");
    assert_ne!(
        legacy_status, 0,
        "legacy token callers stay refused even inside the person's shell: {legacy_reply}"
    );
    assert!(
        legacy_reply.contains("permission_denied"),
        "legacy: {legacy_reply}"
    );
    let (stop_status, stop_reply) = result("person.stop");
    assert_ne!(
        stop_status, 0,
        "daemon lifecycle commands stay refused even in the person's shell (#7871): {stop_reply}"
    );
    assert!(
        stop_reply.contains("permission_denied"),
        "person.stop: {stop_reply}"
    );
    for case in ["agent", "detached"] {
        let (status, reply) = result(case);
        assert_ne!(status, 0, "{case} started a terminal: {reply}");
        assert!(reply.contains("permission_denied"), "{case}: {reply}");
        let (mobile_status, mobile_reply) = result(&format!("{case}.mobile"));
        assert_ne!(
            mobile_status, 0,
            "{case} bypassed user-only CLI refusal: {mobile_reply}"
        );
        assert!(
            mobile_reply.contains("permission_denied"),
            "{case}.mobile: {mobile_reply}"
        );
        let (auto_status, auto_reply) = result(&format!("{case}.auto"));
        assert_ne!(
            auto_status, 0,
            "{case} bypassed automation refusal: {auto_reply}"
        );
        assert!(
            auto_reply.contains("automation_authority"),
            "{case}.auto: {auto_reply}"
        );
        let (cmd_status, cmd_reply) = result(&format!("{case}.cmd"));
        assert_ne!(
            cmd_status, 0,
            "{case} bypassed saved-command proposals refusal: {cmd_reply}"
        );
        let (stop_status, stop_reply) = result(&format!("{case}.stop"));
        assert_ne!(
            stop_status, 0,
            "{case} bypassed daemon stop refusal: {stop_reply}"
        );
        assert!(
            stop_reply.contains("permission_denied"),
            "{case}.stop: {stop_reply}"
        );
    }
}
