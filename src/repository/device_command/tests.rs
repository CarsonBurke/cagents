use super::*;
use crate::github::GitHubService;
use std::os::unix::fs::symlink;

struct Checkout {
    _root: tempfile::TempDir,
    /// The checkout, canonical, as the daemon selects it.
    path: PathBuf,
    /// A directory beside it, outside the checkout.
    outside: PathBuf,
}

fn checkout() -> Checkout {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("demo");
    let outside = root.path().join("elsewhere");
    fs::create_dir_all(path.join("src")).unwrap();
    fs::create_dir(&outside).unwrap();
    Checkout {
        path: path.canonicalize().unwrap(),
        outside: outside.canonicalize().unwrap(),
        _root: root,
    }
}

fn git(_checkout: &Path) -> RepositoryService<SystemProcessExecutor> {
    RepositoryService::system("git")
}

fn device(spec: &CommandSpec) -> DeviceCommand {
    DeviceCommand::from_spec(spec).unwrap()
}

fn authorized(spec: &CommandSpec, worktree: &Path) -> CommandSpec {
    device(spec)
        .authorize(worktree)
        .unwrap_or_else(|refusal| panic!("{spec:?} was refused: {refusal}"))
}

fn refusal(spec: &CommandSpec, worktree: &Path) -> String {
    match device(spec).authorize(worktree) {
        Ok(spec) => panic!("{spec:?} was allowed"),
        Err(refusal) => refusal,
    }
}

fn oid(seed: char) -> Oid {
    Oid::parse(seed.to_string().repeat(40)).unwrap()
}

/// Every Git command a review makes is one the device runs, rebuilt with
/// the same arguments, environment and limits the service gave it.
#[test]
fn the_git_a_review_makes_is_allowed_as_the_service_built_it() {
    let checkout = checkout();
    let service = git(&checkout.path);
    let worktree = checkout.path.as_path();
    let fetch = |refspec: &str| {
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-recurse-submodules",
                "--no-write-fetch-head",
                "--refmap=",
                "--end-of-options",
                "origin",
                refspec,
            ],
        )
    };
    let commands = [
        service.remotes_command(worktree),
        service.git_read(
            worktree,
            ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        ),
        service.git_read(
            worktree,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                "refs/cagents/pull/7/head^{commit}",
            ],
        ),
        fetch("+refs/pull/7/head:refs/cagents/pull/7/head"),
        fetch("+refs/heads/main:refs/cagents/pull/7/base"),
        service
            .git_read(
                worktree,
                ["merge-base", oid('a').as_str(), oid('b').as_str()],
            )
            .env("GIT_NO_LAZY_FETCH", "1"),
        service.git_read(
            worktree,
            ["for-each-ref", "--format=%(refname)", "refs/cagents/pull/"],
        ),
        service.git_mutation(
            worktree,
            [
                "update-ref",
                "-d",
                "--end-of-options",
                "refs/cagents/pull/7/base",
            ],
        ),
        service.git_read(
            worktree,
            [
                "diff-tree",
                "-r",
                "-z",
                "--no-commit-id",
                "--find-renames",
                "--no-color",
                "--numstat",
                oid('a').as_str(),
                oid('b').as_str(),
            ],
        ),
        service.git_literal_read(
            worktree,
            ["ls-tree", "-z", oid('a').as_str(), "--", "src/lib.rs"],
        ),
        service
            .git_read(worktree, ["cat-file", "--batch"])
            .stdin(format!("{}\n", oid('a')).into_bytes())
            .output_limits(1 << 20, 4096),
    ];
    for spec in commands {
        let command = device(&spec);
        // What crosses to the device reads back as it was sent.
        let request = RepositoryRequest::Command {
            worktree: worktree.to_path_buf(),
            command: command.clone(),
        };
        let wire: RepositoryRequest =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(wire, request);
        let rebuilt = authorized(&spec, worktree);
        assert_eq!(rebuilt.program, Path::new("git"));
        assert_eq!(rebuilt.arguments, spec.arguments, "{spec:?}");
        assert_eq!(rebuilt.environment, spec.environment);
        assert_eq!(rebuilt.removed_environment, spec.removed_environment);
        assert_eq!(rebuilt.stdin, spec.stdin);
        assert_eq!(
            (rebuilt.stdout_limit, rebuilt.stderr_limit),
            (spec.stdout_limit, spec.stderr_limit)
        );
        assert_eq!(
            request.mutates(),
            spec.arguments
                .iter()
                .any(|argument| argument == "fetch" || argument == "update-ref"),
            "{spec:?}"
        );
    }
}

/// gh's reads and the review's changes are allowed: `pr view`, GraphQL as
/// arguments or on standard input, and the two REST calls a review makes.
#[test]
fn the_gh_a_review_makes_is_allowed() {
    let checkout = checkout();
    let gh = GitHubService::system("gh");
    let graphql = gh.gh_command([
        "api",
        "graphql",
        "--include",
        "--hostname",
        "github.com",
        "-f",
        "query=query($owner:String!){viewer{login}}",
        "-F",
        "number=7",
        "-f",
        "owner=octo-org",
    ]);
    let batch = gh
        .gh_command([
            "api",
            "graphql",
            "--include",
            "--hostname",
            "github.com",
            "--method",
            "POST",
            "--input",
            "-",
        ])
        .stdin(br#"{"query":"mutation{x}"}"#.to_vec());
    let compare = gh.gh_command([
        "api",
        "--include",
        "--hostname",
        "github.com",
        "repos/octo-org/demo/compare/aaaa...bbbb",
    ]);
    let comment = gh.gh_command([
        "api",
        "--include",
        "--hostname",
        "github.com",
        "--method",
        "POST",
        "repos/octo-org/demo/pulls/7/comments",
        "--raw-field",
        "body=Looks good",
        "--raw-field",
        "path=src/lib.rs",
    ]);
    let view = gh.gh_command([
        "pr",
        "view",
        "7",
        "-R",
        "github.com/octo-org/demo",
        "--json",
        "number,title,headRefOid",
    ]);
    for spec in [graphql, batch, compare, comment, view] {
        let rebuilt = authorized(&spec, &checkout.path);
        assert_eq!(rebuilt.program, Path::new("gh"));
        assert_eq!(rebuilt.arguments, spec.arguments);
        assert_eq!(rebuilt.environment, spec.environment);
        assert_eq!(rebuilt.stdin, spec.stdin);
    }
}

/// Nothing else runs: other programs, other Git and gh commands, options
/// that run programs or name files, and settings or environment the
/// services never give.
#[test]
fn anything_else_is_refused() {
    let checkout = checkout();
    let worktree = checkout.path.as_path();
    let service = git(worktree);
    let gh = GitHubService::system("gh");
    let refused_git = [
        service.git_mutation(worktree, ["push", "origin", "main"]),
        service.git_mutation(worktree, ["config", "core.pager", "sh -c id"]),
        service.git_mutation(worktree, ["checkout", "main"]),
        service.git_read(worktree, ["diff-tree", "--output=/tmp/x", "HEAD"]),
        service.git_read(worktree, ["diff-tree", "--ext-diff", "HEAD"]),
        service.git_read(worktree, ["cat-file", "--batch", "--textconv"]),
        service.git_read(worktree, ["for-each-ref", "--shell", "--format=%(refname)"]),
        // A fetch may write only the review's own refs, from a named remote.
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--end-of-options",
                "origin",
                "+refs/pull/7/head:refs/heads/main",
            ],
        ),
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--upload-pack=touch /tmp/x",
                "--end-of-options",
                "origin",
                "+refs/pull/7/head:refs/cagents/pull/7/head",
            ],
        ),
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--end-of-options",
                "ext::sh -c id",
                "+refs/pull/7/head:refs/cagents/pull/7/head",
            ],
        ),
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--end-of-options",
                "/srv/other",
                "+refs/pull/7/head:refs/cagents/pull/7/head",
            ],
        ),
        service.git_mutation(
            worktree,
            [
                "fetch",
                "--end-of-options",
                "../other",
                "+refs/pull/7/head:refs/cagents/pull/7/head",
            ],
        ),
        service.git_mutation(
            worktree,
            ["update-ref", "-d", "--end-of-options", "refs/heads/main"],
        ),
        service.git_mutation(
            worktree,
            [
                "update-ref",
                "-d",
                "--end-of-options",
                "refs/cagents/pull/7/head/x",
            ],
        ),
        CommandSpec::new("git").args(["config", "-z", "--get-regexp", r"^remote\."]),
        service
            .git_read(worktree, ["merge-base", "a", "b"])
            .env("GIT_SSH_COMMAND", "touch /tmp/x"),
        service
            .git_read(worktree, ["merge-base", "a", "b"])
            .env("GIT_PAGER", "less"),
        service
            .git_read(worktree, ["merge-base", "a", "b"])
            .env_remove("HOME"),
        RepositoryService::system("git")
            .git_read(worktree, ["merge-base", "a", "b"])
            .args(["-c", "core.sshCommand=touch /tmp/x"]),
        CommandSpec::new("git").args([
            "-C",
            &worktree.display().to_string(),
            "-c",
            "core.pager=sh",
            "log",
        ]),
    ];
    for spec in refused_git {
        let refused = refusal(&spec, worktree);
        assert!(refused.contains("refused"), "{refused}");
    }
    let refused_gh = [
        gh.gh_command(["repo", "delete", "octo-org/demo", "--yes"]),
        gh.gh_command(["pr", "merge", "7"]),
        gh.gh_command(["pr", "view", "7", "--web"]),
        gh.gh_command(["api", "--method", "DELETE", "repos/octo-org/demo"]),
        gh.gh_command(["api", "repos/octo-org/demo/actions/secrets"]),
        gh.gh_command([
            "api",
            "--method",
            "POST",
            "repos/octo-org/demo/pulls/7/merge",
        ]),
        gh.gh_command(["api", "repos/octo-org/demo/compare/../../user...x"]),
        gh.gh_command(["api", "graphql", "--input", "/home/demo/.ssh/id_ed25519"]),
        gh.gh_command(["api", "graphql", "-F", "query=@/home/demo/.ssh/id_ed25519"]),
        gh.gh_command(["api", "graphql", "--header", "Authorization: token x"]),
        gh.gh_command(["api", "graphql", "--hostname", "evil.example", "--paginate"]),
        gh.gh_command(["auth", "token"]),
        gh.gh_command(["extension", "exec", "x"]),
        gh.gh_command(["api", "graphql"]).env("GH_TOKEN", "x"),
    ];
    for spec in refused_gh {
        let refused = refusal(&spec, worktree);
        assert!(refused.contains("refused"), "{refused}");
    }
    // Only gh and Git are described at all.
    for program in ["sh", "/usr/bin/git", "./gh"] {
        let error = DeviceCommand::from_spec(&CommandSpec::new(program).arg("-c")).unwrap_err();
        assert!(error.contains("only gh and Git"), "{error}");
    }
}

/// A command names its directory inside the request's checkout, and runs
/// in it as resolved, so neither `-C`, a working directory, nor a link in
/// the checkout reaches another repository on the device.
#[test]
fn a_command_stays_inside_its_checkout() {
    let checkout = checkout();
    let worktree = checkout.path.as_path();
    let service = git(worktree);
    let remotes = |directory: &Path| service.remotes_command(directory);

    let inner = authorized(&remotes(&worktree.join("src")), worktree);
    assert_eq!(inner.arguments[1], worktree.join("src").into_os_string());

    for escape in [
        checkout.outside.clone(),
        worktree.join(".."),
        worktree.join("src/../../elsewhere"),
    ] {
        let escaped = refusal(&remotes(&escape), worktree);
        assert!(escaped.contains("outside"), "{escaped}");
    }
    // A link in the checkout is followed, and refused where it leads out.
    symlink(&checkout.outside, worktree.join("link")).unwrap();
    let linked = refusal(&remotes(&worktree.join("link")), worktree);
    assert!(linked.contains("outside"), "{linked}");
    // A link that stays inside is given resolved.
    symlink(worktree.join("src"), worktree.join("inner")).unwrap();
    let resolved = authorized(&remotes(&worktree.join("inner")), worktree);
    assert_eq!(resolved.arguments[1], worktree.join("src").into_os_string());

    // gh's working directory is held to the checkout as well.
    let gh = GitHubService::system("gh");
    let view = |directory: &Path| {
        gh.gh_command(["pr", "view", "7", "-R", "octo-org/demo", "--json", "number"])
            .cwd(directory)
    };
    assert_eq!(
        authorized(&view(worktree), worktree).current_dir.as_deref(),
        Some(worktree)
    );
    assert!(refusal(&view(&checkout.outside), worktree).contains("outside"));
    assert!(refusal(&view(Path::new("relative")), worktree).contains("absolute"));

    // Git without a checkout is refused, rather than run wherever the
    // daemon happens to be.
    let bare = CommandSpec::new("git").args(["-c", "core.fsmonitor=false", "merge-base", "a", "b"]);
    assert!(refusal(&bare, worktree).contains("doesn't name the checkout"));
}

/// A command holding something only this process has can't be described
/// to a device.
#[test]
fn a_command_holding_local_resources_is_not_sent() {
    let file = tempfile::tempfile().unwrap();
    let spec = CommandSpec::new("git")
        .arg("status")
        .inherit_file(Arc::new(file))
        .unwrap();
    assert!(spec.holds_local_resources());
    let error = DeviceCommand::from_spec(&spec).unwrap_err();
    assert!(error.contains("this computer"), "{error}");
    assert!(!CommandSpec::new("git").holds_local_resources());
}

/// A command's outcome reaches the window as the device's process gave it,
/// binary output included.
#[test]
fn a_commands_outcome_reads_back_as_it_was() {
    let output = ProcessOutput {
        exit_code: Some(0),
        signal: None,
        success: true,
        stdout: vec![0, 159, 146, 150, b'\n'],
        stderr: b"warning\n".to_vec(),
    };
    let failure = ProcessFailure {
        kind: ProcessFailureKind::TimedOut,
        program: "gh".into(),
        exit_code: None,
        signal: Some(9),
        stdout: vec![255],
        stderr: b"slow".to_vec(),
        message: "timed out".into(),
        started: true,
    };
    for outcome in [Ok(output), Err(failure)] {
        let reply = RepositoryReply::Command(outcome.clone());
        let wire: RepositoryReply =
            serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap();
        assert_eq!(wire.into_command().unwrap(), outcome);
    }
}
