use cagents::process::{
    CancellationToken, CommandSpec, ProcessExecutor, ProcessOutput, SystemProcessExecutor,
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

const ISSUE_ID: &str = "2b498c52-7dc7-4c76-ad59-dfc488c40111";
const TEAM_ID: &str = "2b498c52-7dc7-4c76-ad59-dfc488c40222";
const KEY: &str = "fixture-linear-secret";
// Let the production keyring's 15-second deadline report its own error before
// this independent guard terminates a stuck CLI and its process group.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(22);
const OUTPUT_LIMIT: usize = 1024 * 1024;

fn isolated(mut command: CommandSpec) -> CommandSpec {
    // Keep the invoking agent's authority unchanged while excluding host tools,
    // credentials, Git overrides and configuration from private fixtures.
    for (name, _) in std::env::vars_os() {
        if name != std::ffi::OsStr::new(cagents::agent_execution::AUTHORITY_ENV) {
            command = command.env_remove(name);
        }
    }
    command
        .timeout(COMMAND_TIMEOUT)
        .output_limits(OUTPUT_LIMIT, OUTPUT_LIMIT)
}

fn capture(command: CommandSpec) -> ProcessOutput {
    SystemProcessExecutor
        .execute(&command, &CancellationToken::new())
        .unwrap_or_else(|error| panic!("bounded fixture process failed: {error:?}"))
}

struct Fixture {
    root: tempfile::TempDir,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(".cagents-fixture-root"), "").unwrap();
        fs::create_dir_all(root.path().join("bin/lib")).unwrap();
        fs::write(
            root.path().join("bin/lib/fixture-home.sh"),
            include_str!("../../../../tests/fixtures/lib/fixture-home.sh"),
        )
        .unwrap();
        fs::write(
            root.path().join("bin/curl"),
            include_bytes!("../../../../tests/fixtures/linear-curl.sh"),
        )
        .unwrap();
        fs::set_permissions(
            root.path().join("bin/curl"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        // Missing-key behavior must not depend on a CI host's Secret Service
        // installation or desktop environment. Specific keyring tests replace it.
        let keyring = root.path().join("bin/secret-tool");
        fs::write(&keyring, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&keyring, fs::Permissions::from_mode(0o700)).unwrap();
        let f = Self { root };
        let output = capture(
            isolated(CommandSpec::new("git"))
                .args(["init", "-q", "--template="])
                .cwd(f.path())
                .env("HOME", f.path())
                .env("PATH", "/usr/bin:/bin")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1"),
        );
        assert!(output.success, "{output:?}");
        f.read(json!({"issue":{
            "id": ISSUE_ID,"identifier":"ENG-12","title":"Fixture issue","description":"Body",
            "team":{"id":TEAM_ID,"key":"ENG"}, "state":{"id":TEAM_ID,"name":"In Progress","type":"started"},
            "labels":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}},
            "comments":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}
        }}));
        f.mutation(
            json!({"issueUpdate":{"success":true,"issue":{"id":ISSUE_ID,"title":"Updated"}},
            "issueCreate":{"success":true,"issue":{"id":ISSUE_ID}},
            "commentCreate":{"success":true,"comment":{"id":TEAM_ID,"body":"Done"}}}),
        );
        f
    }
    fn path(&self) -> &Path {
        self.root.path()
    }
    fn read(&self, data: Value) {
        fs::write(self.path().join("read"), json!({"data":data}).to_string()).unwrap();
    }
    fn mutation(&self, data: Value) {
        fs::write(
            self.path().join("mutation"),
            json!({"data":data}).to_string(),
        )
        .unwrap();
    }
    fn command(&self, args: &[&str]) -> CommandSpec {
        self.invocation(true, args)
    }
    /// The command `args` name, printing JSON when `json` says.
    fn invocation(&self, json: bool, args: &[&str]) -> CommandSpec {
        let command = isolated(CommandSpec::new(env!("CARGO_BIN_EXE_cagents")))
            .env("HOME", self.path())
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.path().join("bin").display()),
            )
            .env("LINEAR_FIXTURE", self.path())
            .env("LINEAR_API_KEY", KEY)
            .env("CAGENTS_LINEAR_API_KEY_WORK", KEY)
            .cwd(self.path());
        if json { command.arg("--json") } else { command }.args(args.iter().copied())
    }
    fn without_api_key(&self, args: &[&str]) -> CommandSpec {
        let mut command = self.command(args);
        // CommandSpec applies removals before explicit overrides. Remove the
        // fixture override too so these tests really exercise the keyring.
        command
            .environment
            .remove(std::ffi::OsStr::new("LINEAR_API_KEY"));
        command.env_remove("LINEAR_API_KEY")
    }
    fn run(&self, args: &[&str]) -> ProcessOutput {
        capture(self.command(args))
    }
    fn success(&self, args: &[&str]) -> Value {
        let o = self.run(args);
        assert!(
            o.success,
            "{args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v["ok"], true);
        v["data"].clone()
    }
    fn failure(&self, args: &[&str]) -> Value {
        let o = self.run(args);
        assert!(!o.success, "{args:?}");
        assert!(!String::from_utf8_lossy(&o.stderr).contains(KEY));
        serde_json::from_slice::<Value>(&o.stderr).unwrap()["error"].clone()
    }
    fn request(&self) -> String {
        fs::read_to_string(self.path().join("request")).unwrap()
    }
    fn calls(&self) -> usize {
        fs::read_to_string(self.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

#[test]
fn issue_reads_link_current_and_unlink_need_no_daemon() {
    let f = Fixture::new();
    assert_eq!(
        f.success(&[
            "linear",
            "issue",
            "https://linear.app/team/issue/ENG-12/title",
            "--full"
        ])["id"],
        ISSUE_ID
    );
    assert!(
        !fs::read_to_string(f.path().join("argv"))
            .unwrap()
            .contains(KEY)
    );
    assert!(f.request().contains("public-file-urls-expire-in: 300"));
    f.success(&["linear", "--workspace", "work", "link", "ENG-12"]);
    assert_eq!(f.success(&["linear", "issue", "--current"])["id"], ISSUE_ID);
    let calls = f.calls();
    assert_eq!(
        f.failure(&["linear", "--workspace", "other", "issue", "--current"])["kind"],
        "linear_input"
    );
    assert_eq!(f.calls(), calls);
    f.success(&["linear", "unlink"]);
    let tombstone: Value =
        serde_json::from_slice(&fs::read(f.path().join(".git/cagents-linear.json")).unwrap())
            .unwrap();
    assert_eq!(tombstone["version"], 2);
    assert!(
        tombstone["issue"].is_null(),
        "explicit unlink must remain distinguishable from pristine absence during creator recovery"
    );
    assert_eq!(
        f.failure(&["linear", "issue", "--current"])["kind"],
        "linear_issue_required"
    );
}

#[test]
fn inherited_git_overrides_cannot_redirect_worktree_link() {
    let f = Fixture::new();
    let other = Fixture::new();
    let o = capture(
        f.command(&["linear", "link", "ENG-12"])
            .env("GIT_DIR", other.path().join(".git"))
            .env("GIT_WORK_TREE", other.path())
            .env("GIT_COMMON_DIR", other.path().join(".git")),
    );
    assert!(o.success, "{}", String::from_utf8_lossy(&o.stderr));
    assert!(f.path().join(".git/cagents-linear.json").exists());
    assert!(!other.path().join(".git/cagents-linear.json").exists());
}

#[test]
fn paginated_search_preserves_cursor_and_truncation() {
    let f = Fixture::new();
    f.read(json!({"searchIssues":{"nodes":[{"identifier":"ENG-12"}],"pageInfo":{"hasNextPage":true,"endCursor":"next"}}}));
    let v = f.success(&[
        "linear", "search", "fixture", "--limit", "1", "--cursor", "previous",
    ]);
    assert_eq!(v["pageInfo"]["hasNextPage"], true);
    assert!(f.request().contains("previous"));
    assert!(f.request().contains("first\\\":1"));
}

/// #7395: a page holds 20 rows for a reader and 50 for a script, and the
/// text names the whole command for the next page.
#[test]
fn a_page_reads_as_many_as_its_reader_wants_and_names_the_next() {
    let f = Fixture::new();
    f.read(json!({"issue":{"comments":{"nodes":[{"id":"c1","body":"Looks good","user":{"name":"Ada"}}],"pageInfo":{"hasNextPage":true,"endCursor":"next_2"}}}}));
    f.success(&["linear", "comments", "--id", "ENG-12"]);
    assert!(f.request().contains("first\\\":50"), "{}", f.request());
    let o = capture(f.invocation(false, &["linear", "comments", "--id", "ENG-12"]));
    assert!(o.success, "{}", String::from_utf8_lossy(&o.stderr));
    assert!(f.request().contains("first\\\":20"), "{}", f.request());
    let human = String::from_utf8_lossy(&o.stdout);
    assert!(
        human
            .trim_end()
            .ends_with(" linear comments --id ENG-12 --after=next_2` lists the next page")
            && human.contains("\nhint: `cagents "),
        "{human}"
    );
}

#[test]
fn setters_use_resolved_ids_and_uncertain_writes_are_single_attempt() {
    let f = Fixture::new();
    f.success(&["linear", "link", "ENG-12"]);
    f.success(&["linear", "set", "--current", "title", "Updated"]);
    assert!(f.request().contains(ISSUE_ID));
    assert!(f.request().contains("Updated"));
    fs::write(
        f.path().join("mutation"),
        "{\"data\":null,\"errors\":[{\"message\":\"internal failure\"}]}",
    )
    .unwrap();
    let before = f.calls();
    let error = f.failure(&["linear", "set", "--current", "title", "Next"]);
    assert_eq!(error["kind"], "linear_write_unconfirmed");
    assert_eq!(
        f.calls() - before,
        2,
        "one read and one write; no mutation retry"
    );
}

#[test]
fn missing_credentials_and_invalid_inputs_fail_without_network() {
    let f = Fixture::new();
    let o = capture(f.without_api_key(&["linear", "issue", "ENG-12"]));
    assert!(!o.success);
    assert_eq!(
        serde_json::from_slice::<Value>(&o.stderr).unwrap()["error"]["kind"],
        "linear_auth_required"
    );
    f.failure(&["linear", "issue", "https://evil.test/issue/ENG-12"]);
    f.failure(&["linear", "search", "x", "--limit", "101"]);
    assert_eq!(f.calls(), 0);
}

#[test]
fn create_uncertainty_preserves_uuid_and_selected_workspace() {
    let f = Fixture::new();
    fs::write(f.path().join("mutation"), "{}").unwrap();
    let error = f.failure(&[
        "linear",
        "--workspace",
        "work",
        "create",
        "--team",
        TEAM_ID,
        "--title",
        "New ticket",
        "--request-id",
        ISSUE_ID,
    ]);
    assert_eq!(error["kind"], "linear_write_unconfirmed");
    assert_eq!(error["details"]["writeContext"]["requestId"], ISSUE_ID);
    assert_eq!(error["details"]["writeContext"]["issueId"], ISSUE_ID);
    assert_eq!(error["details"]["writeContext"]["workspace"], "WORK");
    assert_eq!(
        f.calls(),
        1,
        "a UUID team needs no metadata lookup or write retry"
    );
}

#[test]
fn comments_accept_multiline_stdin_and_resolved_issue_id() {
    let f = Fixture::new();
    let output = capture(
        f.command(&[
            "linear",
            "comment",
            "add",
            "--id",
            "ENG-12",
            "--body-file",
            "-",
            "--request-id",
            TEAM_ID,
        ])
        .stdin(b"Done.\n\nPR: https://github.com/org/repo/pull/1\n".to_vec()),
    );
    assert!(
        output.success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let request = f.request();
    assert!(request.contains(ISSUE_ID));
    assert!(request.contains(TEAM_ID));
    assert!(request.contains("PR: https://github.com/org/repo/pull/1"));
    assert_eq!(f.calls(), 2);
}

#[test]
fn ambiguous_metadata_never_selects_first_match_for_a_write() {
    let f = Fixture::new();
    f.read(
        json!({"teams":{"nodes":[{"id":TEAM_ID,"key":"ENG"},{"id":ISSUE_ID,"key":"ENG"}],
        "pageInfo":{"hasNextPage":false,"endCursor":null}}}),
    );
    let error = f.failure(&["linear", "create", "--team", "ENG", "--title", "Ambiguous"]);
    let message = error["message"].as_str().unwrap();
    assert!(
        message.contains(TEAM_ID) && message.contains(ISSUE_ID),
        "{message}"
    );
    assert_eq!(f.calls(), 1);
    assert!(!f.request().contains("mutation("));
}

#[test]
fn team_only_updates_and_empty_label_sets_send_the_intended_fields() {
    let f = Fixture::new();
    f.success(&["linear", "save-issue", "--id", "ENG-12", "--team", ISSUE_ID]);
    assert!(f.request().contains("teamId"));
    f.success(&["linear", "label", "set", "--id", "ENG-12"]);
    assert!(f.request().contains("labelIds\\\":[]"));
}

#[test]
fn label_names_include_parent_teams_but_exclude_unrelated_teams() {
    let f = Fixture::new();
    let inherited = "2b498c52-7dc7-4c76-ad59-dfc488c40333";
    f.read(json!({
        "issue":{"id":ISSUE_ID,"team":{"id":TEAM_ID}},
        "team":{"id":TEAM_ID,"parent":{"id":ISSUE_ID}},
        "issueLabels":{"nodes":[
            {"id":inherited,"name":"Bug","team":{"id":ISSUE_ID}},
            {"id":TEAM_ID,"name":"Bug","team":{"id":"unrelated"}}
        ],"pageInfo":{"hasNextPage":false,"endCursor":null}}
    }));
    fs::write(
        f.path().join("parent-team"),
        json!({"data":{"team":{"id":ISSUE_ID,"parent":null}}}).to_string(),
    )
    .unwrap();
    f.success(&["linear", "label", "add", "--id", "ENG-12", "Bug"]);
    assert!(f.request().contains(inherited));
    assert!(f.request().contains("addedLabelIds"));
}

#[test]
fn issue_context_connections_are_pageable() {
    let f = Fixture::new();
    f.read(
        json!({"issue":{"comments":{"nodes":[{"id":ISSUE_ID,"body":"Markdown"}],
        "pageInfo":{"hasNextPage":true,"endCursor":"more-comments"}}}}),
    );
    let result = f.success(&[
        "linear", "comments", "--id", "ENG-12", "--limit", "1", "--cursor", "previous",
    ]);
    assert_eq!(result["nodes"][0]["body"], "Markdown");
    assert_eq!(result["pageInfo"]["endCursor"], "more-comments");
    assert!(f.request().contains("previous"));
}

#[test]
fn uncertain_relation_deletion_identifies_relation_without_mistaking_it_for_issue() {
    let f = Fixture::new();
    fs::write(f.path().join("mutation"), "{}").unwrap();
    let error = f.failure(&["linear", "relation", "remove", TEAM_ID]);
    assert_eq!(error["kind"], "linear_write_unconfirmed");
    assert_eq!(error["details"]["writeContext"]["objectId"], TEAM_ID);
    assert!(error["details"]["writeContext"]["issueId"].is_null());
    assert!(error["message"].as_str().unwrap().contains(TEAM_ID));
}

#[test]
fn stored_key_authenticates_without_shell_environment_and_environment_overrides_it() {
    let f = Fixture::new();
    let helper = f.path().join("bin/secret-tool");
    fs::write(&helper, "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$LINEAR_FIXTURE/keyring-argv\"\nprintf '%s' 'fixture-keyring-secret'\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
    let output = capture(f.without_api_key(&["linear", "issue", "ENG-12"]));
    assert!(
        output.success,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        f.request()
            .contains("Authorization: fixture-keyring-secret")
    );
    let keyring_args = fs::read_to_string(f.path().join("keyring-argv")).unwrap();
    assert!(keyring_args.contains("com.carson.cagents.linear"));
    assert!(keyring_args.contains("default"));
    assert!(!keyring_args.contains("fixture-keyring-secret"));
    fs::remove_file(f.path().join("keyring-argv")).unwrap();
    f.success(&["linear", "issue", "ENG-12"]);
    assert!(f.request().contains(&format!("Authorization: {KEY}")));
    assert!(
        !f.path().join("keyring-argv").exists(),
        "environment override avoids the keyring entirely"
    );
}

#[test]
fn team_and_state_names_use_filtered_connections_without_metadata_scans() {
    let f = Fixture::new();
    f.read(json!({"teams":{"nodes":[{"id":TEAM_ID,"name":"Engineering","key":"ENG"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}));
    fs::write(f.path().join("mutation"), "{}").unwrap();
    f.failure(&[
        "linear",
        "create",
        "--team",
        "engineering",
        "--title",
        "New",
    ]);
    assert_eq!(
        f.calls(),
        2,
        "one filtered lookup and one attempted mutation"
    );
    // The fixture keeps every request, making the actual transport contract visible.
    let history = fs::read_to_string(f.path().join("requests")).unwrap();
    assert!(history.contains("$filter:TeamFilter!"));
    assert!(history.contains("eqIgnoreCase"));
    assert!(history.contains("engineering"));
    let f = Fixture::new();
    f.read(json!({
        "issue":{"id":ISSUE_ID,"team":{"id":TEAM_ID}},
        "workflowStates":{"nodes":[{"id":ISSUE_ID,"name":"In Progress","team":{"id":TEAM_ID}}],"pageInfo":{"hasNextPage":false,"endCursor":null}}
    }));
    f.success(&["linear", "set", "--id", "ENG-12", "status", "In Progress"]);
    assert_eq!(
        f.calls(),
        3,
        "one issue read, one filtered state lookup, one mutation"
    );
    let history = fs::read_to_string(f.path().join("requests")).unwrap();
    assert!(history.contains("$filter:WorkflowStateFilter!"));
    assert!(history.contains("eqIgnoreCase"));
}

#[test]
fn unavailable_keyring_helper_reports_the_install_and_unlock_action() {
    let f = Fixture::new();
    let missing = f.path().join("missing-bin");
    fs::create_dir(&missing).unwrap();
    let output = capture(
        f.without_api_key(&["linear", "issue", "ENG-12"])
            .env("PATH", &missing),
    );
    assert!(!output.success);
    let error = serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"].clone();
    assert_eq!(error["kind"], "linear_keyring_unavailable");
    assert!(error["message"].as_str().unwrap().contains("secret-tool"));
    assert!(error["message"].as_str().unwrap().contains("unlock"));
    assert_eq!(f.calls(), 0);
}

#[test]
fn keyring_lookup_service_failure_preserves_guidance_without_exposing_diagnostics() {
    let f = Fixture::new();
    let helper = f.path().join("bin/secret-tool");
    fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s' 'private-fixture-diagnostic' >&2\nexit 1\n",
    )
    .unwrap();
    let output = capture(f.without_api_key(&["linear", "issue", "ENG-12"]));
    assert!(!output.success);
    let error = serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"].clone();
    assert_eq!(error["kind"], "linear_keyring_unavailable");
    assert!(error["message"].as_str().unwrap().contains("unlock"));
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(!diagnostics.contains("private-fixture-diagnostic"));
    assert!(output.stdout.is_empty());
    assert_eq!(f.calls(), 0);

    // Genuine absence retains the normal credential fallback rather than
    // reporting the private service as unavailable.
    fs::write(&helper, "#!/bin/sh\nexit 1\n").unwrap();
    let missing = capture(f.without_api_key(&["linear", "issue", "ENG-12"]));
    assert!(!missing.success);
    let error = serde_json::from_slice::<Value>(&missing.stderr).unwrap()["error"].clone();
    assert_eq!(error["kind"], "linear_auth_required");
    assert_eq!(f.calls(), 0);
}

#[test]
fn keyring_stderr_writer_cannot_extend_the_original_helper_deadline() {
    use std::{process::Child, time::Instant};

    // The fixture owns this original holder throughout. Transfer just stderr's
    // write descriptor rather than launching an unowned background descendant.
    struct Holder(Child);
    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let f = Fixture::new();
    let script = r#"import array, os, pathlib, select, socket, sys
root = pathlib.Path(sys.argv[1])
with socket.socket(socket.AF_UNIX) as server:
    server.bind(str(root / 'stderr-socket'))
    server.listen(1)
    server.settimeout(60)
    (root / 'stderr-ready').write_text('ready')
    connection, _ = server.accept()
    with connection:
        connection.settimeout(60)
        _, ancillary, _, _ = connection.recvmsg(1, socket.CMSG_SPACE(4))
    assert len(ancillary) == 1
    level, kind, payload = ancillary[0]
    assert level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS
    descriptors = array.array('i')
    descriptors.frombytes(payload)
    assert len(descriptors) == 1
    try:
        (root / 'stderr-held').write_text('held')
        # Until the test lets go, which is after the command has returned.
        select.select([sys.stdin], [], [])
    finally:
        os.close(descriptors[0])
"#;
    let mut holder = Holder(
        Command::new("/usr/bin/python3")
            .args(["-c", script])
            .arg(f.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let ready_by = Instant::now() + Duration::from_secs(60);
    while !f.path().join("stderr-ready").exists() {
        assert!(
            Instant::now() < ready_by,
            "private stderr holder did not start"
        );
        assert!(holder.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(10));
    }
    fs::write(
        f.path().join("bin/secret-tool"),
        r#"#!/usr/bin/python3
import array, os, socket
with socket.socket(socket.AF_UNIX) as client:
    client.connect(os.path.join(os.environ['LINEAR_FIXTURE'], 'stderr-socket'))
    client.sendmsg([b'x'], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array('i', [2]))])
raise SystemExit(1)
"#,
    )
    .unwrap();
    // The helper's deadline is 15 seconds. A command that waited for the
    // held stderr instead would wait for the holder, which lets go only after
    // the command returns.
    let command = f.without_api_key(&["linear", "issue", "ENG-12"]);
    let (sender, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(capture(command));
    });
    let output = finished
        .recv_timeout(Duration::from_secs(15 + 60))
        .expect("the command outlived its helper's deadline");
    assert!(
        f.path().join("stderr-held").exists(),
        "actual stderr descriptor was not held"
    );
    assert!(
        holder.0.try_wait().unwrap().is_none(),
        "holder must still own the open writer"
    );
    assert!(!output.success);
    let error = serde_json::from_slice::<Value>(&output.stderr).unwrap()["error"].clone();
    assert_eq!(error["kind"], "linear_keyring_unavailable");
    assert!(output.stdout.is_empty());
    assert_eq!(f.calls(), 0);
    drop(holder.0.stdin.take());
    let settled_by = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = holder.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            Instant::now() < settled_by,
            "private stderr holder did not settle after releasing stdin"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// #1188: a key saved once is found by sessions without the shell's
/// environment, and never leaves the keyring by way of output or arguments.
#[test]
fn a_saved_key_is_checked_stored_used_and_removed() {
    let f = Fixture::new();
    // A keyring of one file per account, named by the last argument.
    let helper = f.path().join("bin/secret-tool");
    fs::write(
        &helper,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >>\"$LINEAR_FIXTURE/keyring-argv\"\n\
         operation=$1\nfor account; do :; done\nfile=\"$LINEAR_FIXTURE/key-$account\"\n\
         case $operation in\nstore) cat >\"$file\" ;;\nlookup) [ -f \"$file\" ] && cat \"$file\" ;;\n\
         clear) rm -f \"$file\" ;;\nesac\n",
    )
    .unwrap();
    f.read(json!({"viewer":{"name":"Ada","organization":{"name":"Fixture Works"}}}));
    let run = |args: &[&str], stdin: &str| {
        let output = capture(f.without_api_key(args).stdin(stdin.as_bytes().to_vec()));
        for printed in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(printed).contains("saved-secret"));
        }
        output
    };
    let data = |output: &ProcessOutput| {
        assert!(
            output.success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["data"].clone()
    };

    // An agent's session can't change the key every session uses.
    for change in ["set", "remove"] {
        let refused = capture(
            f.without_api_key(&["linear", "key", change])
                .env(cagents::agent_execution::AUTHORITY_ENV, "not-a-person")
                .stdin(b"saved-secret\n".to_vec()),
        );
        assert!(!refused.success);
        let refused = serde_json::from_slice::<Value>(&refused.stderr).unwrap();
        assert_eq!(refused["error"]["kind"], "permission_denied");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("`cagents linear key {change}`")),
            "{message}"
        );
    }

    let nothing = run(&["linear", "key", "set"], "\n");
    assert!(!nothing.success);
    assert_eq!(f.calls(), 0);

    // A key that couldn't be checked isn't saved.
    fs::write(f.path().join("fail"), "").unwrap();
    assert!(!run(&["linear", "key", "set"], "saved-secret\n").success);
    assert!(!f.path().join("key-default").exists());
    fs::remove_file(f.path().join("fail")).unwrap();

    let saved = data(&run(&["linear", "key", "set"], "saved-secret\n"));
    assert_eq!(saved["organization"], "Fixture Works");
    assert_eq!(saved["overridden_by"], Value::Null);
    assert_eq!(
        fs::read_to_string(f.path().join("key-default")).unwrap(),
        "saved-secret"
    );
    assert!(f.request().contains("Authorization: saved-secret"));

    f.read(json!({"issue":{"id": ISSUE_ID}}));
    data(&run(&["linear", "issue", "ENG-12"], ""));
    assert!(f.request().contains("Authorization: saved-secret"));

    // A workspace's key is its own, and the one in the environment wins.
    f.read(json!({"viewer":{"name":"Ada","organization":{"name":"Fixture Works"}}}));
    let work = data(&run(
        &["linear", "--workspace", "work", "key", "set"],
        "saved-secret-2\n",
    ));
    assert_eq!(work["overridden_by"], "CAGENTS_LINEAR_API_KEY_WORK");
    assert!(f.path().join("key-workspace:WORK").exists());

    assert_eq!(
        data(&run(&["linear", "key", "remove"], ""))["removed"],
        true
    );
    assert!(!f.path().join("key-default").exists());
    assert!(f.path().join("key-workspace:WORK").exists());
    assert_eq!(
        data(&run(&["linear", "key", "remove"], ""))["removed"],
        false
    );
    let missing = run(&["linear", "issue", "ENG-12"], "");
    let missing = serde_json::from_slice::<Value>(&missing.stderr).unwrap();
    let message = missing["error"]["message"].as_str().unwrap();
    assert!(message.contains("`cagents linear key set`"), "{message}");

    let arguments = fs::read_to_string(f.path().join("keyring-argv")).unwrap();
    assert!(!arguments.contains("saved-secret"), "{arguments}");
}
