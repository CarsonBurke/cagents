use super::*;
use cagents::process::shell_quote;

fn key(owner: &str, name: &str, number: u64) -> Reference {
    Reference::PullRequest(PullRequestKeyOrd {
        repository: RepoKeyOrd {
            host: "github.com".into(),
            port: None,
            owner: owner.into(),
            name: name.into(),
        },
        number,
    })
}

fn branch(repository: Option<(&str, &str)>, name: &str) -> Reference {
    Reference::Branch {
        repository: repository.map(|(owner, name)| RepoKeyOrd {
            host: "github.com".into(),
            port: None,
            owner: owner.into(),
            name: name.into(),
        }),
        name: name.into(),
    }
}

/// A bare `#number` in prose whose message names `message`, none of them
/// with this number.
fn bare(number: u64, message: &[(&str, &str)]) -> Reference {
    numbered_bare(number, message, false)
}

/// A bare `#number` in prose whose message names `message`, which name this
/// number when `numbered`.
fn numbered_bare(number: u64, message: &[(&str, &str)], numbered: bool) -> Reference {
    Reference::Bare {
        number,
        numbered,
        message: message
            .iter()
            .map(|(owner, name)| RepoKeyOrd {
                host: "github.com".into(),
                port: None,
                owner: (*owner).into(),
                name: (*name).into(),
            })
            .collect(),
    }
}

fn of(signals: &[Signal]) -> Vec<(Reference, Relation)> {
    signals
        .iter()
        .map(|signal| (signal.reference.clone(), signal.relation))
        .collect()
}

#[test]
fn gh_pr_create_output_names_the_created_pull_request() {
    let signals = command(
        "cd /work/app && gh pr create --title 'Fix #12 crash' --body \"See https://github.com/o/r/pull/3\"",
        "Creating pull request for feat into main in o/r\n\nhttps://github.com/O/R/pull/42\n",
        Some(true),
    );
    // The body's own link is a mention; the printed URL is the creation.
    // Repository spelling folds to one case.
    assert_eq!(
        of(&signals),
        vec![
            (key("o", "r", 3), Relation::Mentioned),
            (key("o", "r", 42), Relation::Created),
        ]
    );
}

#[test]
fn only_the_url_create_prints_last_is_created_and_a_failed_create_creates_nothing() {
    // The script's output is shared: #5 is what `gh pr view` printed.
    let signals = command(
        "gh pr view 5 --json url && gh pr create --fill",
        "{\"url\":\"https://github.com/o/r/pull/5\"}\nhttps://github.com/o/r/pull/6\n",
        Some(true),
    );
    assert_eq!(
        of(&signals),
        vec![
            (key("o", "r", 6), Relation::Created),
            (Reference::Number(5), Relation::Mentioned),
        ]
    );
    let signals = command(
        "gh pr create --fill",
        "could not create: https://github.com/o/r/pull/7 is not reachable",
        Some(false),
    );
    assert!(of(&signals).is_empty());
}

#[test]
fn heredoc_prose_does_not_hide_a_later_pull_request_create() {
    let script = "cat >pr.md <<'PR BODY' 3<<-EXAMPLE\n\
        Don't run the following command.\n\
        gh pr merge 7\n\
        PR BODY\n\
        \tgh pr create --fill\n\
        \tEXAMPLE\n\
        gh pr create --body-file pr.md";
    let output = "https://github.com/o/r/pull/42\n";
    for script in [
        script.to_owned(),
        format!("/bin/bash -lc {}", shell_quote(script)),
    ] {
        assert_eq!(
            of(&command(&script, output, Some(true))),
            vec![(key("o", "r", 42), Relation::Created)]
        );
        assert!(command(&script, output, Some(false)).is_empty());
    }
}

#[test]
fn unquoted_heredoc_joins_escaped_newlines_before_matching_the_delimiter() {
    for script in [
        "cat <<EOF\nprefix\\\nEOF\ngh pr merge 7\nEOF\ngh pr view 8",
        "cat <<-EOF\nE\\\n\tOF\ngh pr merge 7\n\tEOF\ngh pr view 8",
    ] {
        assert_eq!(
            of(&command(script, "", Some(true))),
            vec![(Reference::Number(8), Relation::Mentioned)]
        );
    }
}

#[test]
fn create_uses_its_own_output_and_exit_status() {
    let output = "https://github.com/o/r/pull/42";
    for script in [
        "gh pr create --fill | cat",
        "cd /work/app && gh pr create --fill |\n /bin/cat",
        "gh pr create --fill && gh pr view --web",
        "(cd /work/app && gh pr create --fill 2>&1)",
        "/bin/bash --noprofile --norc -lc 'gh pr create --fill'",
        "cat <<-EOF\n\\\n\tEOF\ngh pr create --fill",
        "gh pr create --body \"$(cat <<< text\n)\"",
        "gh pr create --title '--dry-run'",
    ] {
        assert!(
            of(&command(script, output, Some(true)))
                .contains(&(key("o", "r", 42), Relation::Created)),
            "{script}"
        );
        assert!(
            !of(&command(script, output, Some(false)))
                .contains(&(key("o", "r", 42), Relation::Created)),
            "{script}"
        );
    }
    for script in [
        "cat <<'EOF'\nDon't mention this example.\nEOF\ngh pr create --fill || gh pr view 42 --json url",
        "gh pr create --fill; gh pr view 42 --json url",
        "gh pr view 42 --jq .url && gh pr create --fill | cat",
        "gh pr create --fill | cat <&3",
        "gh pr create --fill | cat 0>&3",
        "gh pr create --fill | cat <>result",
        "gh pr create --fill &",
        "true ||\n gh pr create --fill",
        "true || (cd /work/app && gh pr create --fill)",
        "gh pr view 42 --jq .url && gh pr create --fill >/dev/null",
        "gh pr view 42 --jq .url && gh pr create --fill 1>&-",
        "gh pr view 42 --jq .url && gh pr create --fill; result=$?",
        "gh pr create --dry-run",
    ] {
        assert!(
            command(script, output, Some(true))
                .iter()
                .all(|signal| signal.relation != Relation::Created),
            "{script}"
        );
    }
}

#[test]
fn provider_trailers_can_follow_the_created_pull_request_url() {
    let output = "https://github.com/o/r/pull/42\n\
        Process exited with code 0\n\
        Wall time: 0.2 seconds\n\
        Original token count: 12\n\
        <system-reminder>Example: https://github.com/o/r/pull/50\n\
        </system-reminder>\n";
    assert_eq!(
        of(&command("gh pr create --fill", output, None)),
        vec![(key("o", "r", 42), Relation::Created)]
    );
    assert!(
        command(
            "gh pr create --fill",
            &output.replace("code 0", "code 1"),
            None
        )
        .is_empty()
    );
    assert!(
        command(
            "gh pr create --fill",
            "https://github.com/o/r/pull/42\nfailed to create",
            None
        )
        .is_empty()
    );
}

#[test]
fn a_command_that_cannot_be_lexed_preserves_explicit_mentions() {
    assert_eq!(
        of(&command(
            "gh pr create --body 'Broken quote for https://github.com/o/r/pull/41",
            "https://github.com/o/r/pull/42\nExit code: 1",
            Some(false)
        )),
        vec![
            (key("o", "r", 41), Relation::Mentioned),
            (key("o", "r", 42), Relation::Mentioned),
        ]
    );
}

#[test]
fn gh_flags_with_and_without_values_keep_the_selector() {
    assert_eq!(
        of(&command("gh pr checks --fail-fast 12", "", Some(true))),
        vec![(Reference::Number(12), Relation::Mentioned)]
    );
    assert_eq!(
        of(&command("gh pr view --color never 13", "", Some(true))),
        vec![(Reference::Number(13), Relation::Mentioned)]
    );
}

#[test]
fn short_flags_that_are_switches_in_one_subcommand_do_not_swallow_the_selector() {
    assert_eq!(
        of(&command("gh pr merge -r -d 12", "", Some(true))),
        vec![(Reference::Number(12), Relation::Updated)]
    );
    assert_eq!(
        of(&command("gh pr merge -m 12", "", Some(true))),
        vec![(Reference::Number(12), Relation::Updated)]
    );
    assert_eq!(
        of(&command("gh pr review -a 12", "", Some(true))),
        vec![(Reference::Number(12), Relation::Reviewed)]
    );
    assert_eq!(
        of(&command(
            "gh pr review -r -b 'needs tests' 14",
            "",
            Some(true)
        )),
        vec![(Reference::Number(14), Relation::Reviewed)]
    );
    // In `edit` and `create` they take values.
    assert_eq!(
        of(&command("gh pr edit -m v2 15", "", Some(true))),
        vec![(Reference::Number(15), Relation::Updated)]
    );
}

#[test]
fn an_existing_pull_request_reported_by_create_is_the_branch_s_not_a_new_one() {
    let signals = command(
        "gh pr create --fill",
        "a pull request for branch \"feat\" into branch \"main\" already exists:\nhttps://github.com/o/r/pull/9",
        Some(false),
    );
    assert_eq!(of(&signals), vec![(key("o", "r", 9), Relation::CheckedOut)]);
    assert!(!Relation::CheckedOut.holds());
}

/// What `gh pr create` 2.106.0 prints to stderr beside the address of `url`.
fn waiting_hint(url: &str) -> String {
    format!(
        "hint: if you need to wait for this pull request to be reviewed, merged, or closed before continuing, use this instead of polling:\n    \
         gh event listen --resource {url} --event com.github.pull_request.review.submitted.v1,com.github.pull_request.state.changed.v1\n  \
         - It prints the first event as a JSON line on stdout and exits; run it again to wait for the next one.\n  \
         - Add `--timeout` to stop waiting after a while, for example `--timeout 30m`; it then exits with status 8.\n  \
         - Events carry no details; read the pull request to see what changed.\n  \
         - It misses changes made before it starts, so read the pull request once it is running.\n  \
         - See `gh event listen --help` for other event types.\n  \
         - Event subscriptions are in preview and may not be enabled for your account.\n"
    )
}

#[test]
fn the_created_pull_request_is_found_around_the_hint_gh_prints() {
    let url = "https://github.com/o/r/pull/42";
    let hint = waiting_hint(url);
    let other = waiting_hint("https://github.com/o/r/pull/5");
    let push = "remote: Create a pull request for 'feat' on GitHub by visiting:\n\
        remote:      https://github.com/o/r/pull/new/feat\n";
    let created = (key("o", "r", 42), Relation::Created);
    let signals_of =
        |script: &str, output: &str, succeeded| of(&command(script, output, succeeded));

    for (script, output, succeeded) in [
        // As the last command, with and without the hint, in either order.
        ("gh pr create --fill", format!("{url}\n"), Some(true)),
        ("gh pr create --fill", format!("{url}\n{hint}"), Some(true)),
        ("gh pr create --fill", format!("{hint}{url}\n"), Some(true)),
        (
            "gh pr create --fill",
            format!("{url}\n{hint}Process exited with code 0\n"),
            None,
        ),
        (
            "git push -q; gh pr create --fill",
            format!("{push}{url}\n{hint}"),
            Some(true),
        ),
        (
            "gh pr view 5 && gh pr create --fill",
            format!("title:\tEarlier\n{other}{url}\n{hint}"),
            Some(true),
        ),
        // Among other commands, whose exit status says nothing of it.
        (
            "gh pr create --fill; git rev-parse HEAD",
            format!("{url}\n{hint}7f31bb3d04d22ffc6f9d72957f87d881f0a2099f\n"),
            Some(true),
        ),
        (
            "gh pr create --fill; ps -e | grep -c editor",
            format!("{url}\n{hint}0\n"),
            Some(false),
        ),
        (
            "gh pr create --fill | tail -1",
            format!("{hint}{url}\n"),
            Some(true),
        ),
        (
            "gh pr create --fill 2>&1 | grep http",
            format!(
                "{url}\n{}\n",
                hint.lines().nth(1).expect("the hint's command")
            ),
            Some(true),
        ),
        (
            "bash -c 'gh pr create --fill; date'",
            format!("{url}\n{hint}Tue Dec  1 10:00:00 UTC 2026\n"),
            Some(true),
        ),
    ] {
        assert!(
            signals_of(script, &output, succeeded).contains(&created),
            "{script}\n{output}"
        );
    }

    for (script, output, succeeded) in [
        // The hint alone, or a different address on its own line.
        ("gh pr create --fill", hint.clone(), Some(true)),
        ("gh pr create --fill; date", hint.clone(), Some(true)),
        (
            "gh pr create --fill; cat notes",
            format!("{other}{url}\n"),
            Some(true),
        ),
        // A log holds another create's output.
        (
            "tail other.log; gh pr create --fill; date",
            format!("https://github.com/o/r/pull/5\n{other}{url}\n{hint}"),
            Some(true),
        ),
        (
            "gh pr create --fill; tail other.log",
            format!("{url}\n{hint}https://github.com/o/r/pull/5\n{other}"),
            Some(true),
        ),
        // Another `gh` could have printed both, or the create never run.
        (
            "gh pr create --fill; url=$(gh pr view --json url --jq .url); echo \"$url\"",
            format!("{hint}{url}\n"),
            Some(true),
        ),
        (
            "gh pr create --fill; timeout 60 gh pr view 42 --json url --jq .url",
            format!("{url}\n{hint}"),
            Some(true),
        ),
        (
            "cat created.log || gh pr create --fill",
            format!("{url}\n{hint}"),
            Some(true),
        ),
        (
            "gh pr create --fill; gh pr view 42 --json url --jq .url",
            format!("{url}\n{hint}"),
            Some(true),
        ),
        (
            "bash -c 'gh pr create --fill; date'; bash -c 'gh pr view 42 --json url --jq .url'",
            format!("{url}\n{hint}"),
            Some(true),
        ),
        (
            "gh pr view 42 --json url --jq .url && gh pr create --fill",
            format!("{url}\n{hint}"),
            Some(false),
        ),
    ] {
        assert!(
            signals_of(script, &output, succeeded)
                .iter()
                .all(|(_, relation)| *relation != Relation::Created),
            "{script}\n{output}"
        );
    }

    // The branch had it already.
    let existing = format!(
        "a pull request for branch \"feat\" into branch \"main\" already exists:\n{url}\n{hint}"
    );
    for (script, output) in [
        ("gh pr create --fill", existing.clone()),
        ("gh pr create --fill; date", existing.clone()),
        (
            "gh pr create --fill 2>&1 | tee log; tail -1 log",
            format!("{existing}{url}\n"),
        ),
    ] {
        assert_eq!(
            signals_of(script, &output, Some(false)),
            vec![(key("o", "r", 42), Relation::CheckedOut)],
            "{script}"
        );
    }
}

#[test]
fn git_push_output_names_branches_and_the_repository_they_went_to() {
    let output = "Enumerating objects: 5, done.\n\
        remote: Create a pull request for 'feat/x' on GitHub by visiting:\n\
        remote:      https://github.com/me/r/pull/new/feat/x\n\
        To github.com:me/r.git\n \
        * [new branch]      feat/x -> feat/x\n\
        branch 'feat/x' set up to track 'origin/feat/x'.\n";
    let signals = command("git push -u origin feat/x", output, Some(true));
    assert_eq!(
        of(&signals),
        vec![(branch(Some(("me", "r")), "feat/x"), Relation::Pushed)]
    );
}

#[test]
fn a_fetch_beside_a_push_in_one_script_is_not_a_push() {
    let output = "From github.com:o/r\n \
        * [new branch]      other      -> origin/other\n \
        * branch            main       -> FETCH_HEAD\n\
        To github.com:o/r.git\n   \
        1a2b3c4..5d6e7f8  feat -> feat\n";
    let signals = command("git pull origin main && git push", output, Some(true));
    assert_eq!(
        of(&signals),
        vec![(branch(Some(("o", "r")), "feat"), Relation::Pushed)]
    );
}

#[test]
fn forced_and_fast_forward_updates_count_but_rejections_and_deletions_do_not() {
    let output = "To https://github.com/o/r.git\n   \
        1a2b3c4..5d6e7f8  fast -> fast\n \
        + 1a2b3c4...5d6e7f8 forced -> forced (forced update)\n \
        ! [rejected]        stale -> stale (non-fast-forward)\n \
        - [deleted]         gone\n \
        * [new tag]         v1 -> v1\n";
    let signals = command(
        "git push origin fast forced stale :gone v1",
        output,
        Some(false),
    );
    assert_eq!(
        of(&signals),
        vec![
            (branch(Some(("o", "r")), "fast"), Relation::Pushed),
            (branch(Some(("o", "r")), "forced"), Relation::Pushed),
        ]
    );
}

#[test]
fn porcelain_push_output_is_read_too() {
    let output = "To github.com:o/r.git\n*\trefs/heads/feat:refs/heads/feat\t[new branch]\nDone\n";
    let signals = command("git push --porcelain origin feat", output, Some(true));
    assert_eq!(
        of(&signals),
        vec![(branch(Some(("o", "r")), "feat"), Relation::Pushed)]
    );
}

#[test]
fn a_quiet_push_falls_back_to_its_arguments_only_when_it_worked() {
    assert_eq!(
        of(&command("git push -q origin HEAD:feat", "", Some(true))),
        vec![(branch(None, "feat"), Relation::Pushed)]
    );
    assert_eq!(
        of(&command("git -C ../wt push -q", "", Some(true))),
        vec![(
            Reference::CurrentBranch {
                directory: Some("../wt".into())
            },
            Relation::Pushed
        )]
    );
    assert!(command("git push -q origin feat", "", Some(false)).is_empty());
    assert!(command("git push -q origin feat", "", None).is_empty());
    assert!(
        command(
            "git push origin feat",
            "Everything up-to-date\n",
            Some(true)
        )
        .is_empty()
    );
}

#[test]
fn deleting_a_branch_is_not_a_push_of_it() {
    let deleted = "To github.com:o/r.git\n - [deleted]         feat\n";
    for script in [
        "git push --delete origin feat",
        "git push -d origin feat",
        "git push -fd origin feat",
        "git push origin :feat",
        "git push origin +:feat",
        "git push origin :refs/heads/feat",
    ] {
        for output in ["", deleted] {
            assert_eq!(work(script, output, Some(true)), [], "{script}: {output}");
        }
    }
    // What the same push sends is still sent.
    assert_eq!(
        of(&work("git push -q origin :old feat", "", Some(true))),
        [(branch(None, "feat"), Relation::Pushed)]
    );
}

#[test]
fn a_command_whose_output_nobody_saw_did_what_its_exit_status_covers() {
    let pushed = [(branch(None, "feat"), Relation::Pushed)];
    for script in [
        "git push origin feat",
        "cargo test && git push origin feat",
        "cargo test; git push origin feat",
        "git push origin feat && echo done",
        "bash -lc 'git push origin feat'",
    ] {
        assert_eq!(of(&unseen_work(script, Some(true))), pushed, "{script}");
        for succeeded in [Some(false), None] {
            assert_eq!(unseen_work(script, succeeded), [], "{script}");
        }
    }
    for script in [
        "git push origin feat; echo done",
        "git push origin feat || true",
        "git push origin feat 2>&1 | tail -1",
        "git push origin feat &",
        "bash -lc 'git push origin feat; echo done'",
        "bash -lc 'git push origin feat' | cat",
    ] {
        assert_eq!(unseen_work(script, Some(true)), [], "{script}");
    }
}

#[test]
fn a_push_that_did_not_happen_is_not_inferred() {
    let update = "To github.com:o/r.git\n   1a2b3c4..5d6e7f8  feat -> feat\n";
    let refused = "error: failed to push some refs to 'github.com:o/r.git'\n";
    let remote = " ! [remote rejected] feat -> feat (protected branch hook declined)\n";
    for (script, output) in [
        ("git push --dry-run origin feat", update),
        ("git push -n origin feat", update),
        ("git push -fn origin feat", update),
        // The last command's success says nothing of the push's.
        (
            "git push origin feat; echo done",
            "fatal: unable to access\ndone\n",
        ),
        ("git push -q origin feat || true", refused),
        ("git push origin feat 2>&1 | tail -1", refused),
        ("git push origin feat 2>&1 | grep '!'", remote),
        // Nor does a filter's, which may have dropped what says so.
        ("git push origin feat 2>&1 | grep -v error", ""),
        (
            "git push origin feat 2>&1 | tail -2",
            "hint: See the 'Note' for details.\n",
        ),
        ("bash -lc 'git push origin feat' | wc -l", "3\n"),
        ("git commit -qm Fix | sort", ""),
    ] {
        assert_eq!(work(script, output, Some(true)), [], "{script}: {output}");
    }
    let pushed = [(branch(None, "feat"), Relation::Pushed)];
    for (script, output) in [
        // Whatever it printed would be here.
        ("git push -q origin feat 2>&1 | tail -3", ""),
        ("git push -q origin feat 2>&1 | tail -3", "Exit code: 0\n"),
        // The report's last line, which only a push that worked prints.
        (
            "git push -u origin feat 2>&1 | tail -1",
            "branch 'feat' set up to track 'origin/feat'.\n",
        ),
        ("git push -qo ci.skip origin feat", ""),
    ] {
        assert_eq!(
            of(&work(script, output, Some(true))),
            pushed,
            "{script}: {output}"
        );
    }
    assert_eq!(
        of(&work(
            "git push origin feat 2>&1 | tail -2",
            update,
            Some(true)
        )),
        vec![(branch(Some(("o", "r")), "feat"), Relation::Pushed)]
    );
}

#[test]
fn gh_pr_subcommands_rank_by_what_they_do() {
    let cases = [
        ("gh pr checkout 12", Relation::CheckedOut),
        ("gh pr merge 12 --squash", Relation::Updated),
        ("gh pr ready 12", Relation::Updated),
        ("gh pr review 12 --approve -b 'ok'", Relation::Reviewed),
        ("gh pr comment 12 --body 'thanks'", Relation::Reviewed),
        ("gh pr view 12 --json title", Relation::Mentioned),
        ("gh pr checks 12", Relation::Mentioned),
    ];
    for (text, relation) in cases {
        assert_eq!(
            of(&command(text, "", Some(true))),
            vec![(Reference::Number(12), relation)],
            "{text}"
        );
    }
    // A failed action named the pull request but did no work on it.
    assert_eq!(
        of(&command(
            "gh pr merge 12",
            "X Pull request is not mergeable",
            Some(false)
        )),
        vec![(Reference::Number(12), Relation::Mentioned)]
    );
    // Listing pull requests names none in particular.
    assert!(command("gh pr list --state open", "12\tFix\tfeat\tOPEN", Some(true)).is_empty());
}

#[test]
fn gh_selectors_resolve_repository_urls_and_branches() {
    assert_eq!(
        of(&command("gh pr view 7 -R up/r", "", Some(true))),
        vec![(key("up", "r", 7), Relation::Mentioned)]
    );
    assert_eq!(
        of(&command(
            "gh --repo=ghe.example.com/up/r pr merge 7",
            "",
            Some(true)
        )),
        vec![(
            Reference::PullRequest(PullRequestKeyOrd {
                repository: RepoKeyOrd {
                    host: "ghe.example.com".into(),
                    port: None,
                    owner: "up".into(),
                    name: "r".into(),
                },
                number: 7,
            }),
            Relation::Updated
        )]
    );
    assert_eq!(
        of(&command(
            "gh pr checkout https://github.com/up/r/pull/8/files",
            "",
            Some(true)
        )),
        vec![(key("up", "r", 8), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command("gh pr checkout fork-owner:fix-it", "", Some(true))),
        vec![(branch(None, "fix-it"), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command(
            "cd ../wt && gh pr merge --auto --squash",
            "",
            Some(true)
        )),
        vec![(
            Reference::CurrentBranch {
                directory: Some("../wt".into())
            },
            Relation::Updated
        )]
    );
}

#[test]
fn checkouts_name_branches_but_not_paths_commits_or_the_previous_branch() {
    assert_eq!(
        of(&command("git checkout feat", "", Some(true))),
        vec![(branch(None, "feat"), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command(
            "git switch -c new-thing origin/main",
            "",
            Some(true)
        )),
        vec![(branch(None, "new-thing"), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command("git switch --track origin/feat", "", Some(true))),
        vec![(branch(None, "feat"), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command(
            "git worktree add .worktrees/x feat/x",
            "",
            Some(true)
        )),
        vec![(branch(None, "feat/x"), Relation::CheckedOut)]
    );
    assert_eq!(
        of(&command(
            "git worktree add -b feat/y .worktrees/y origin/main",
            "",
            Some(true)
        )),
        vec![(branch(None, "feat/y"), Relation::CheckedOut)]
    );
    assert!(command("git checkout -- src/app.rs", "", Some(true)).is_empty());
    assert!(command("git checkout 1a2b3c4d", "", Some(true)).is_empty());
    assert!(command("git checkout -", "", Some(true)).is_empty());
}

#[test]
fn compound_commands_quotes_comments_and_redirections_are_split() {
    let signals = command(
        "FOO=1 git fetch origin && git checkout feat 2>/dev/null; echo '#3 && gh pr merge 4' # gh pr merge 5\n",
        "",
        Some(true),
    );
    assert_eq!(
        of(&signals),
        vec![(branch(None, "feat"), Relation::CheckedOut)]
    );
}

#[test]
fn prose_mentions_urls_and_hash_numbers_outside_code() {
    let text = "Opened [the fix](https://github.com/o/r/pull/5#issuecomment-1). \
        It supersedes #4, and up/r#6 too.\n\
        Colour `#333` and \n```\n#7 in code\n```\n\
        Anchor #8a, #0 and issue#9 are not references; (#10) is.";
    assert_eq!(
        of(&prose(text)),
        vec![
            (key("o", "r", 5), Relation::Mentioned),
            (key("up", "r", 6), Relation::Mentioned),
            (bare(4, &[("up", "r"), ("o", "r")]), Relation::Mentioned),
            (bare(10, &[("up", "r"), ("o", "r")]), Relation::Mentioned),
        ]
    );
}

#[test]
fn a_bare_number_in_prose_carries_the_repositories_its_message_names() {
    // The repositories a message names a number in, code included, or runs
    // `gh` against, say which repository its bare numbers mean; the first
    // two say whether any is another than the chat's.
    for (text, number, message, numbered) in [
        (
            "Merged `octo/stats#339`; #339 fixed it.",
            339,
            &[("octo", "stats")][..],
            true,
        ),
        (
            "Ran `gh pr list -R me/app,` and #12 is open.",
            12,
            &[("me", "app")],
            false,
        ),
        (
            "See https://github.com/other/x/issues/12 (#12).",
            12,
            &[("other", "x")],
            true,
        ),
        (
            "c/d#1 and a/b#2, then e/f#3; #4 is ours.",
            4,
            &[("c", "d"), ("a", "b")],
            false,
        ),
        (
            "c/d#4 and a/b#2, then e/f#4; #4 is theirs.",
            4,
            &[("c", "d"), ("e", "f")],
            true,
        ),
        ("`ls -R src/app` lists #5.", 5, &[], false),
    ] {
        let found = of(&prose(text));
        assert!(
            found.contains(&(
                numbered_bare(number, message, numbered),
                Relation::Mentioned
            )),
            "{text}: {found:?}"
        );
    }
}

#[test]
fn a_count_of_the_messages_own_points_names_no_pull_request() {
    let text = "Root cause #1 (offline coverage): see #40.\n\
        Root cause #2 (calibration), then #3; acme/tools#7 is upstream.";
    assert_eq!(
        of(&prose(text)),
        vec![
            (key("acme", "tools", 7), Relation::Mentioned),
            (bare(40, &[("acme", "tools")]), Relation::Mentioned),
        ]
    );
    // Without a `#1`, `#2` and `#3` name pull requests, and so does a `#1`
    // without a `#2`.
    assert_eq!(prose("Fixed by #2 and #3.").len(), 2);
    assert_eq!(prose("Merged #1, then #3.").len(), 2);
}

#[test]
fn code_and_link_text_do_not_supply_ordinals_for_genuine_references() {
    for text in [
        "See #1; format the example as `#2`.",
        "See #1.\n\n```sh\n#2 is a comment\n```",
        "See #1 and [step #2](https://example.com).",
    ] {
        assert!(
            of(&prose(text)).contains(&(bare(1, &[]), Relation::Mentioned)),
            "{text}"
        );
    }
}

#[test]
fn prose_keeps_explicit_pull_request_mentions() {
    assert_eq!(
        of(&prose("Merged PRs #1, #2, and #3.")),
        [1, 2, 3].map(|number| (bare(number, &[]), Relation::Mentioned))
    );
    assert_eq!(
        of(&prose(
            "Root cause #1, root cause #2, then #3. Fixed by PR #3."
        )),
        [(bare(3, &[]), Relation::Mentioned)]
    );
    assert_eq!(
        of(&prose(
            "Root cause #1 and #2 (https://github.com/acme/tools/pull/2)."
        )),
        [
            (key("acme", "tools", 2), Relation::Mentioned),
            (
                numbered_bare(2, &[("acme", "tools")], true),
                Relation::Mentioned
            ),
        ]
    );
}

#[test]
fn a_hash_number_after_a_multibyte_character_is_read_without_panicking() {
    // A dash or ideograph right before `#` ends the word before it, as the
    // chat reads it; an accented letter joins it.
    let text = "Four PRs are finished (#1084–#1090).\n\
        Café#12, 日本#13 and up/r#14 — #15.";
    assert_eq!(
        of(&prose(text)),
        vec![
            (key("up", "r", 14), Relation::Mentioned),
            (bare(13, &[("up", "r")]), Relation::Mentioned),
            (bare(15, &[("up", "r")]), Relation::Mentioned),
            (bare(1084, &[("up", "r")]), Relation::Mentioned),
            (bare(1090, &[("up", "r")]), Relation::Mentioned),
        ]
    );
}

/// Every reference the chat links is one the daemon asks about, however
/// Markdown sets it: in emphasis, quotes or a run.
#[test]
fn a_reference_the_chat_links_is_a_mention() {
    let text = "- **#12**: stacked on _#13_, ~~#14~~ and \"#15\".\n\
        - #16, #17 and #18 (#19); **acme/tools#20**.\n\
        Not `#21`, abc#22, #23abc or #24.5.";
    assert_eq!(
        of(&prose(text)),
        vec![
            (key("acme", "tools", 20), Relation::Mentioned),
            (bare(12, &[("acme", "tools")]), Relation::Mentioned),
            (bare(13, &[("acme", "tools")]), Relation::Mentioned),
            (bare(14, &[("acme", "tools")]), Relation::Mentioned),
            (bare(15, &[("acme", "tools")]), Relation::Mentioned),
            (bare(16, &[("acme", "tools")]), Relation::Mentioned),
            (bare(17, &[("acme", "tools")]), Relation::Mentioned),
            (bare(18, &[("acme", "tools")]), Relation::Mentioned),
            (bare(19, &[("acme", "tools")]), Relation::Mentioned),
        ]
    );
}

#[test]
fn non_numbered_urls_are_not_mentions() {
    let text = "See https://github.com/o/r/issues/new, https://github.com/o/r/pull/new/feat, \
        https://api.github.com/repos/o/r/issues/5, https://github.com/o/r/issues/6draft, \
        https://github.com/o/r/pull/7draft and https://github.com/o/r/pulls.";
    assert!(prose(text).is_empty());
}

/// An issue's address in prose is asked about as the issue, or the pull
/// request, its number names, as a chat links it; a command's or a tool's
/// is not, as nothing shows it.
#[test]
fn prose_names_issues_by_their_addresses() {
    let issue = |owner: &str, name: &str, number| {
        let Reference::PullRequest(key) = key(owner, name, number) else {
            unreachable!()
        };
        Reference::Issue(key)
    };
    let text = "Filed [the crash](https://github.com/acme/tools/issues/41), see \
        <https://github.com/Octo/Stats/issues/7#issuecomment-1> and \
        https://github.com/acme/tools/pull/42, also in https://github.com/issues/issues/issues/3 \
        and https://github.com/acme/issues/issues/4.";
    assert_eq!(
        of(&prose(text)),
        vec![
            (key("acme", "tools", 42), Relation::Mentioned),
            (issue("acme", "issues", 4), Relation::Mentioned),
            (issue("acme", "tools", 41), Relation::Mentioned),
            (issue("issues", "issues", 3), Relation::Mentioned),
            (issue("octo", "stats", 7), Relation::Mentioned),
        ]
    );
    assert!(
        command(
            "gh issue view https://github.com/acme/tools/issues/41",
            "",
            Some(true)
        )
        .is_empty()
    );
}

#[test]
fn forge_tools_create_update_and_name_pull_requests() {
    assert_eq!(
        of(&tool(
            "mcp__github__create_pull_request",
            r#"{"owner":"o","repo":"r","title":"x","head":"feat","base":"main"}"#,
            r#"{"number":11,"html_url":"https://github.com/o/r/pull/11"}"#,
            Some(true),
        )),
        vec![(key("o", "r", 11), Relation::Created)]
    );
    // The description it repeats links to others.
    let input = r#"{"owner":"o","repo":"r","body":"After https://github.com/o/r/pull/9"}"#;
    for output in [
        r#"{"body":"After https://github.com/o/r/pull/9 and https://github.com/o/r/pull/10",
            "url":"https://api.github.com/repos/o/r/pulls/11",
            "html_url":"https://github.com/o/r/pull/11"}"#,
        r#"{"id":"1","url":"https://github.com/o/r/pull/11"}"#,
        r#"{"pull_request":{"html_url":"https://github.com/o/r/pull/11"},
            "body":"After https://github.com/o/r/pull/9"}"#,
        "Created https://github.com/o/r/pull/11\n\nAfter https://github.com/o/r/pull/9",
    ] {
        assert_eq!(
            of(&tool(
                "mcp__github__create_pull_request",
                input,
                output,
                Some(true)
            )),
            vec![
                (key("o", "r", 9), Relation::Mentioned),
                (key("o", "r", 11), Relation::Created),
            ],
            "{output}"
        );
    }
    // Which of these is new can't be told, and here none is.
    for output in [
        "https://github.com/o/r/pull/10 https://github.com/o/r/pull/11",
        "After https://github.com/o/r/pull/9",
    ] {
        assert_eq!(
            of(&tool(
                "mcp__github__create_pull_request",
                input,
                output,
                Some(true)
            )),
            vec![(key("o", "r", 9), Relation::Mentioned)],
            "{output}"
        );
    }
    assert_eq!(
        of(&tool(
            "mcp__github__merge_pull_request",
            r#"{"owner":"o","repo":"r","pullNumber":12}"#,
            "merged",
            Some(true),
        )),
        vec![(key("o", "r", 12), Relation::Updated)]
    );
    // It did nothing, but named the pull request.
    assert_eq!(
        of(&tool(
            "mcp__github__merge_pull_request",
            r#"{"owner":"o","repo":"r","pullNumber":12}"#,
            "not mergeable",
            Some(false),
        )),
        vec![(key("o", "r", 12), Relation::Mentioned)]
    );
    // A review is not a pull request it created.
    for name in [
        "mcp__github__create_pull_request_review",
        "mcp__github__create_pending_pull_request_review",
        "mcp__github__add_comment_to_pull_request",
    ] {
        assert_eq!(
            of(&tool(
                name,
                r#"{"owner":"o","repo":"r","pullNumber":12}"#,
                r#"{"html_url":"https://github.com/o/r/pull/12#pullrequestreview-1"}"#,
                None,
            )),
            vec![(key("o", "r", 12), Relation::Reviewed)],
            "{name}"
        );
    }
    // Reading what others said of it, or how it stands, reviews and updates
    // nothing, including camelCase, acronym-prefixed, version-suffixed, and
    // resource-noun names.
    for name in [
        "mcp__github__get_pull_request_comments",
        "mcp__github__get_pull_request_reviews",
        "mcp__github__get_pull_request_reviews__v2",
        "mcp__github__get_pull_request_merge_status",
        "mcp__forge__listPullRequestComments",
        "mcp__forge__pullRequestRead",
        "mcp__forge__githubGetPullRequest",
        "mcp__forge__pullRequestCommentsList",
        "mcp__forge__PRGetPullRequestComments",
        "github / get_pull_request_review_comments",
        "GITHUB_LIST_REVIEW_COMMENTS_ON_A_PULL_REQUEST",
        "GITHUB_CHECK_IF_A_PULL_REQUEST_HAS_BEEN_MERGED",
        "check_pull_request_mergeability",
        "show_pull_request_comments",
        "describePullRequestComments",
        "retrieve_pull_request_comments",
        "inspect_pull_request_comments",
        "query_pull_request_reviews",
        "summarize_pull_request_reviews",
        "lookup_pull_request_comments",
        "get_pull_request_comment_reply",
        "get_pull_request_review_reply",
        "list_pull_request_comment_edit_history",
        "get_pull_request_review_edit_history",
        "pull_request_merge_status_get",
        "pull_request_merge_status_get_v2_alpha",
        "pull_request_update_history_list",
        "pull_request_review_get_by_id",
        "pull_request_comment_get_by_id",
        "pull_request_review_comments_get_all",
        "pull_request_review_list_for_user",
        "is_pull_request_merged",
        "has_pull_request_reviews",
        "count_pull_request_comments",
        "get_pull_request_details_and_review_comments",
        "get_pull_request_and_review_comments",
        "get_pull_request_status_and_comment_count",
        "get_pull_request_diff_or_comment_thread",
        "get_pull_request_comments_and_merge_status",
        "get_pull_request_checks_and_merge_status",
        "get_pull_request_files_and_update_time",
        "pull_request_review_read",
        "mark_pull_request_as_read",
        "add_read_only_label_to_pull_request",
    ] {
        assert_eq!(
            of(&tool(
                name,
                r#"{"owner":"o","repo":"r","pullNumber":12}"#,
                r#"[{"body":"Rename this"}]"#,
                Some(true),
            )),
            vec![(key("o", "r", 12), Relation::Mentioned)],
            "{name}"
        );
    }
    assert!(only_reads("pullRequestRead"));
    assert!(only_reads("githubGetPullRequest"));
    assert!(only_reads("pullRequestCommentsList"));
    assert!(only_reads("PRGetComments"));
    assert!(only_reads("mcp__github__get_pull_request_merge_status"));
    assert!(only_reads("mcp__github__get_pull_request_reviews__v2"));
    assert!(only_reads("get_pull_request_comment_reply"));
    assert!(only_reads("list_pull_request_comment_edit_history"));
    assert!(only_reads("pull_request_merge_status_get"));
    assert!(only_reads("pull_request_merge_status_get_v2_alpha"));
    assert!(only_reads("pull_request_update_history_list"));
    assert!(only_reads("pull_request_review_get_by_id"));
    assert!(only_reads("pull_request_comment_get_by_id"));
    assert!(only_reads("pull_request_review_comments_get_all"));
    assert!(only_reads("pull_request_review_list_for_user"));
    assert!(only_reads("pull_request_reviews_for_user_list"));
    assert!(only_reads("pull_request_comments_by_author_get"));
    assert!(only_reads("pull_request_comments_on_line_get"));
    assert!(only_reads("pull_request_read_comment_reply"));
    assert!(only_reads("pull_request_view_comment_reply"));
    assert!(only_reads("pull_request_comment_reply_get"));
    assert!(only_reads("pull_request_review_reply_read"));
    assert!(only_reads("is_pull_request_merged"));
    assert!(only_reads("has_pull_request_reviews"));
    assert!(only_reads("count_pull_request_comments"));
    assert!(only_reads("get_pull_request_details_and_review_comments"));
    assert!(only_reads("get_pull_request_and_review_comments"));
    assert!(only_reads("get_pull_request_status_and_comment_count"));
    assert!(only_reads("get_pull_request_diff_or_comment_thread"));
    assert!(only_reads("get_pull_request_comments_and_merge_status"));
    assert!(only_reads("get_pull_request_checks_and_merge_status"));
    assert!(only_reads("get_pull_request_files_and_update_time"));
    assert!(!only_reads("mark_pull_request_as_read"));
    assert!(!only_reads("pull_request_mark_as_read"));
    assert!(!only_reads("pull_request_set_read"));
    assert!(!only_reads("pull_request_review_mark_read"));
    assert!(!only_reads("pull_request_create_from_search"));
    assert!(!only_reads("pull_request_update_from_view"));
    assert!(!only_reads("github_pull_request_update_from_view"));
    assert!(!only_reads("pull_request_merge_from_search"));
    assert!(!only_reads("pull_request_review_post_from_read"));
    assert!(!only_reads("review_pull_request_from_search"));
    assert!(!only_reads("comment_on_pull_request_after_read"));
    assert!(!only_reads("reply_to_pull_request_comment"));
    assert!(!only_reads("get_pull_request_and_update_title"));
    assert!(!only_reads("get_pull_request_and_update_body"));
    assert!(!only_reads("pull_request_get_and_update_body"));
    assert!(!only_reads("get_pull_request_and_edit_body"));
    assert!(!only_reads("pull_request_review_and_get"));
    assert!(!only_reads("pull_request_comment_and_get"));
    assert!(!only_reads("add_read_only_label_to_pull_request"));
    assert!(!only_reads("create_pull_request_from_search"));
    assert!(!only_reads("update_pull_request_from_view"));
    assert!(!only_reads("find_and_update_pull_request"));
    assert!(!only_reads("get_or_update_pull_request"));
    assert!(!only_reads("read_and_merge_pull_request"));
    assert!(!only_reads("get_pull_request_and_comment"));
    assert!(!only_reads("read_and_review_pull_request"));
    assert!(!only_reads(
        "mcp__github__get_pull_request_and_request_review"
    ));
    assert!(!only_reads("pull_request_view_update"));
    assert!(!only_reads("pull_request_review_read_mark"));
    // State-mutating and compound tools that mention a read word retain their
    // write relation.
    for (name, expected) in [
        (
            "mcp__github__create_pull_request_from_search",
            Relation::Created,
        ),
        ("pull_request_create_from_search", Relation::Created),
        (
            "mcp__github__update_pull_request_from_view",
            Relation::Updated,
        ),
        ("pull_request_update_from_view", Relation::Updated),
        ("github_pull_request_update_from_view", Relation::Updated),
        ("pull_request_merge_from_search", Relation::Updated),
        (
            "mcp__github__merge_pull_request_after_search",
            Relation::Updated,
        ),
        (
            "mcp__github__post_pull_request_review_from_read",
            Relation::Reviewed,
        ),
        ("pull_request_review_post_from_read", Relation::Reviewed),
        ("review_pull_request_from_search", Relation::Reviewed),
        ("comment_on_pull_request_after_read", Relation::Reviewed),
        ("reply_to_pull_request_comment", Relation::Reviewed),
        ("get_pull_request_and_update_title", Relation::Updated),
        ("get_pull_request_and_edit_body", Relation::Mentioned),
        ("find_and_update_pull_request", Relation::Updated),
        ("get_or_update_pull_request", Relation::Updated),
        ("read_and_merge_pull_request", Relation::Updated),
        ("get_pull_request_and_comment", Relation::Reviewed),
        ("read_and_review_pull_request", Relation::Reviewed),
        (
            "mcp__github__get_pull_request_and_request_review",
            Relation::Reviewed,
        ),
        ("pull_request_view_update", Relation::Updated),
        ("mcp__code-review__merge_pull_request", Relation::Updated),
        ("code-review / create_pull_request", Relation::Created),
    ] {
        assert_eq!(
            of(&tool(
                name,
                r#"{"owner":"o","repo":"r","pullNumber":12}"#,
                r#"{"html_url":"https://github.com/o/r/pull/12"}"#,
                Some(true),
            )),
            vec![(key("o", "r", 12), expected)],
            "{name}"
        );
    }
    assert_eq!(
        of(&tool(
            "mcp__github__pull_request_review_write",
            r#"{"owner":"o","repo":"r","pullNumber":12,"method":"create"}"#,
            "",
            Some(true),
        )),
        vec![(key("o", "r", 12), Relation::Reviewed)]
    );
    // What the server is called says nothing of the tool.
    for name in [
        "mcp__github-read-write__create_pull_request",
        "github-read-write / create_pull_request",
    ] {
        assert_eq!(
            of(&tool(
                name,
                r#"{"owner":"o","repo":"r","title":"Digits"}"#,
                r#"{"html_url":"https://github.com/o/r/pull/12"}"#,
                Some(true),
            )),
            vec![(key("o", "r", 12), Relation::Created)],
            "{name}"
        );
    }
    assert_eq!(
        of(&tool(
            "mcp__github__get_pull_request",
            r#"{"owner":"o","repo":"r","pull_number":"13"}"#,
            r#"{"body":"links https://github.com/o/r/pull/99"}"#,
            None,
        )),
        // Output of a read names the pull requests it found, not ones the
        // conversation pointed at.
        vec![(key("o", "r", 13), Relation::Mentioned)]
    );
    assert!(
        tool(
            "Read",
            r#"{"file_path":"/x"}"#,
            "#12 https://github.com/o/r/pull/1",
            Some(true),
        )
        .is_empty()
    );
}

#[test]
fn a_reference_keeps_its_strongest_relation() {
    let signals = command(
        "gh pr view 5 && gh pr checkout 5 && gh pr merge 5",
        "",
        Some(true),
    );
    // Checking a pull request out ranks above merging it: the issue's order
    // is creation or pushes, then edits or checkouts, then everything else.
    assert_eq!(
        of(&signals),
        vec![(Reference::Number(5), Relation::CheckedOut)]
    );
}

#[test]
fn a_shell_wrapped_command_is_read_inside_its_wrapper() {
    assert_eq!(
        of(&command(
            "/bin/bash -lc 'cd /w && gh pr checkout 21'",
            "",
            Some(true)
        )),
        vec![(Reference::Number(21), Relation::CheckedOut)]
    );
}

/// A commit is work on its branch; what a conversation points at doesn't
/// include it.
#[test]
fn a_commit_is_work_on_the_branch_it_was_made_on() {
    let here = |name: &str| (branch(None, name), Relation::Edited);
    let current = |directory: Option<&str>| {
        let directory = directory.map(str::to_owned);
        (Reference::CurrentBranch { directory }, Relation::Edited)
    };
    for (script, output, succeeded, expected) in [
        (
            "git commit -m Fix",
            "[fix/login 1a2b3c4] Fix\n 1 file changed\n",
            Some(true),
            vec![here("fix/login")],
        ),
        (
            "git commit -m Start",
            "[main (root-commit) 1a2b3c4] Start\n",
            None,
            vec![here("main")],
        ),
        // On no branch.
        (
            "git commit -m Fix",
            "[detached HEAD 1a2b3c4] Fix\n",
            None,
            vec![],
        ),
        ("git commit -qm Fix", "", Some(true), vec![current(None)]),
        (
            "cd /work/app && cd login && git commit -qam Fix",
            "",
            Some(true),
            vec![current(Some("/work/app/login"))],
        ),
        // Whether these committed anything isn't known, or it is that they
        // didn't.
        ("git commit -qm Fix", "", None, vec![]),
        ("git commit -qm Fix", "", Some(false), vec![]),
        ("git commit --dry-run", "", Some(true), vec![]),
        (
            "git commit -m Fix || true",
            "On branch fix/login\nnothing to commit, working tree clean\n",
            Some(true),
            vec![],
        ),
    ] {
        assert_eq!(
            of(&work(script, output, succeeded)),
            expected,
            "{script}: {output}"
        );
        assert_eq!(command(script, output, succeeded), [], "{script}: {output}");
    }
    // The commit doesn't hide that the branch was checked out.
    let script = "git checkout fix/login && git commit -m Fix";
    let output = "[fix/login 1a2b3c4] Fix\n";
    assert_eq!(
        of(&command(script, output, Some(true))),
        [(branch(None, "fix/login"), Relation::CheckedOut)]
    );
    assert_eq!(of(&work(script, output, Some(true))), [here("fix/login")]);
}

/// What a comment, a log or a file shows of someone else's push or commit
/// is not this command's.
#[test]
fn a_report_another_command_printed_is_no_work() {
    let pasted = "author: someone\n\
        To github.com:them/r.git\n   \
        1a2b3c4..5d6e7f8  theirs -> theirs\n\
        [theirs 1a2b3c4] Their commit\n\
        branch 'theirs' set up to track 'origin/theirs'.\n";
    let ours = "To github.com:o/r.git\n   1a2b3c4..5d6e7f8  mine -> mine\n";
    let mine = [(branch(None, "mine"), Relation::Pushed)];
    let current = |relation| (Reference::CurrentBranch { directory: None }, relation);

    for script in [
        "git push origin mine; gh pr view 12 --comments",
        "git push -u origin mine; cat notes.txt",
        "bash -c 'git push origin mine'; git log",
        "git push origin mine; echo \"$(gh pr view 12 --comments)\"",
        "BODY=$(gh pr view 12 --comments); git push origin mine",
    ] {
        let of_push = |output: &str, succeeded| {
            let mut signals = work(script, output, succeeded);
            signals.retain(|signal| signal.relation.worked_on());
            of(&signals)
        };
        assert_eq!(of_push(pasted, Some(false)), [], "{script}");
        // Its own is still read, but not whose repository it went to.
        assert_eq!(
            of_push(&format!("{ours}{pasted}"), Some(false)),
            mine,
            "{script}"
        );
    }

    for (script, output, succeeded, expected) in [
        (
            "git push; gh pr checks 12",
            pasted.to_owned(),
            None,
            vec![current(Relation::Pushed)],
        ),
        (
            "make && git push; gh pr checks 12",
            pasted.to_owned(),
            None,
            vec![],
        ),
        (
            "cargo test && git push",
            pasted.to_owned(),
            Some(true),
            vec![current(Relation::Pushed)],
        ),
        (
            "git commit -m Fix; git log",
            pasted.to_owned(),
            Some(true),
            vec![],
        ),
        (
            "git commit -am Fix; git log",
            format!("[mine 1a2b3c4] Fix\n{pasted}"),
            Some(true),
            vec![(branch(None, "mine"), Relation::Edited)],
        ),
        (
            "git push --dry-run origin theirs; git push origin mine",
            pasted.to_owned(),
            Some(true),
            mine.to_vec(),
        ),
    ] {
        let mut signals = work(script, &output, succeeded);
        signals.retain(|signal| signal.relation.worked_on());
        assert_eq!(of(&signals), expected, "{script}: {output}");
    }

    // Commands that only report their own work share a line as before.
    let output = format!("[mine 1a2b3c4] Fix\n{ours}https://github.com/o/r/pull/3\n");
    assert_eq!(
        of(&work(
            "git add -A && git commit -m 'Fix' && git push 2>&1 | tail -3; echo \"exit $?\"",
            &output,
            None,
        )),
        [
            (branch(None, "mine"), Relation::Edited),
            (branch(Some(("o", "r")), "mine"), Relation::Pushed),
        ]
    );
    let output = format!("{ours}https://github.com/o/r/pull/3\n");
    // The pull request it created sorts ahead of the branch it pushed.
    let signals = of(&work(
        "git push && cat >pr.md <<'BODY'\nWhat changed.\nBODY\ngh pr create --body-file pr.md",
        &output,
        None,
    ));
    assert!(
        signals.contains(&(branch(Some(("o", "r")), "mine"), Relation::Pushed)),
        "{signals:?}"
    );
}

/// The line's success says nothing of a command it did not depend on.
#[test]
fn work_that_failed_silently_or_was_skipped_does_not_count() {
    for script in [
        "git push origin feat >/dev/null 2>&1; echo done",
        "test -f x && git push origin feat; echo done",
        "test -f x || git push origin feat",
        "git push origin feat || true",
        "git push origin feat & wait",
        "(git push origin feat && true) | cat",
        "(git push origin feat; echo done)",
        "git push -q origin feat | tail -1 > log",
        "bash -c 'git push -q origin feat; echo done'",
        "git commit -qm Fix; echo done",
        "test -f x && git commit -qm Fix; echo done",
    ] {
        for output in ["", "done\n"] {
            assert_eq!(work(script, output, Some(true)), [], "{script}: {output}");
        }
    }
    for script in [
        "git push origin feat >/dev/null 2>&1",
        "git push origin feat >/dev/null 2>&1 && echo done",
        "test -f x && git push -q origin feat",
        "git push -q origin feat && cargo test | tail -1",
        "(git push -q origin feat)",
    ] {
        assert_eq!(
            of(&work(script, "", Some(true))),
            [(branch(None, "feat"), Relation::Pushed)],
            "{script}"
        );
    }
}

/// A branch or number that names no repository is in the one its command
/// went to.
#[test]
fn a_command_says_where_it_went() {
    let to = "To github.com:o/r.git\n * [new branch]      x -> x\n";
    let tracks = "branch 'x' set up to track 'origin/x'.\n";
    for (script, output, expected) in [
        ("git push origin x", "", vec![None]),
        ("cd /a && git push origin x", "", vec![Some("/a")]),
        ("cd /a && cd b && git push origin x", "", vec![Some("/a/b")]),
        (
            "cd /a && cd ~/b && git push origin x",
            "",
            vec![Some("~/b")],
        ),
        ("git -C ../b push origin x", "", vec![Some("../b")]),
        ("cd /a && git -C b push origin x", "", vec![Some("/a/b")]),
        (
            "cd /a && bash -c 'cd b && git push origin x'",
            "",
            vec![Some("/a/b")],
        ),
        // Going elsewhere in a script of its own moves nothing after it.
        (
            "cd /a && bash -c 'cd b' && git push origin x",
            "",
            vec![Some("/a")],
        ),
        // Nor does it in a subshell, also in each pass of a loop.
        (
            "cd /a; (cd b && git push -u origin x); git push -u origin x",
            tracks,
            vec![Some("/a"), Some("/a/b")],
        ),
        (
            "cd /a && for d in b c; do (cd $d && git push -u origin x); done",
            tracks,
            vec![Some("/a/b"), Some("/a/c")],
        ),
        ("cd /a && gh pr merge 7", "", vec![Some("/a")]),
        // Git names the repository itself.
        ("cd /a && git push origin x", to, vec![None]),
        (
            "git -C /a push origin x && git -C /b push origin x",
            "",
            vec![Some("/a"), Some("/b")],
        ),
    ] {
        let signals = command(script, output, Some(true));
        let directories = signals
            .iter()
            .map(|signal| signal.directory.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(directories, expected, "{script}");
    }
}

/// A loop over words the line spells out pushed in each of its passes, as
/// Git reports of each.
#[test]
fn pushes_in_a_loop_count() {
    let output = "== fix/a\nTo github.com:o/r.git\n   1a2b3c4..5d6e7f8  fix/a -> fix/a\n\
        == fix/b\nTo github.com:o/r.git\n * [new branch]      fix/b -> fix/b\n";
    for script in [
        "for b in fix/a fix/b; do echo \"== $b\"; git push origin \"$b\"; done",
        "for b in fix/a fix/b; do echo \"== $b\"; git push origin $b || true; done 2>&1 | tail -5",
        "bash -lc 'for b in fix/a fix/b; do echo \"== $b\"; git push origin $b; done; echo done'",
        "for b in fix/a fix/b; do echo $b | grep -q main && continue; git push origin $b; done",
    ] {
        assert_eq!(
            of(&work(script, output, Some(true))),
            [
                (branch(Some(("o", "r")), "fix/a"), Relation::Pushed),
                (branch(Some(("o", "r")), "fix/b"), Relation::Pushed),
            ],
            "{script}"
        );
    }
    // Where Git says nothing, only the last pass had to work for the line to.
    for script in [
        "for b in fix/a fix/b; do git push -q origin $b; done",
        "for b in fix/a fix/b; do git push -q origin $b; done && echo done",
    ] {
        assert_eq!(
            of(&work(script, "", Some(true))),
            [(branch(None, "fix/b"), Relation::Pushed)],
            "{script}"
        );
    }
}

/// What a loop's words and its success don't show that it did isn't claimed,
/// and conditionals stay unread.
#[test]
fn what_a_loop_may_not_have_pushed_does_not_count() {
    for script in [
        "for b in x y; do git push -q origin $b || true; done",
        "for b in x y; do git push -q origin $b; done; echo done",
        "for b in x y; do git push -q origin $b; done &",
        "for b in x y; do git push -q origin $b && break; done",
        "for b in x y; do test $b = y && continue; git push -q origin $b; done",
        "for b in x y; do b=fix/$b; git push -q origin $b; done",
        "for b in $(cat list); do git push -q origin $b; done",
        "for to in 'origin x'; do git push -q $to; done",
        "for b in x y; do if test -f $b; then git push -q origin $b; fi; done",
        "while read b; do git push -q origin $b; done < list",
        "if test -f x; then git push -q origin x; fi",
    ] {
        assert_eq!(work(script, "", Some(true)), [], "{script}");
    }
    // Which of its passes created what it printed isn't known.
    assert_eq!(
        of(&work(
            "for b in x y; do gh pr create --fill --head $b; done",
            "https://github.com/o/r/pull/1\nhttps://github.com/o/r/pull/2\n",
            Some(true),
        )),
        [
            (key("o", "r", 1), Relation::Mentioned),
            (key("o", "r", 2), Relation::Mentioned),
        ]
    );
}
