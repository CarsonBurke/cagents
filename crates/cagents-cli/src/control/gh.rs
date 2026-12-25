use super::*;
use cagents::{
    control::grammar::gh::Numbered,
    github::issue_status::{self, Answer, FinishedBy, Kind, PullRequestReference, Status},
    github_identity::{GitHubRepoKey, PullRequestKey},
    github_status as pr_status,
    work::IssueState,
};

pub(super) fn execute(command: GhCommand) -> Result<CommandOutput, AppError> {
    let failed = |error: String| AppError::new("github_status", error);
    let cancellation = cagents::process::CancellationToken::new();
    match command {
        GhCommand::PrStatus {
            number,
            repository,
            hostname,
        } => {
            let (repository, numbers) =
                target(repository.as_deref(), &hostname, &[number]).map_err(failed)?;
            let key = PullRequestKey::new(repository, numbers[0])
                .map_err(|error| failed(error.to_string()))?;
            let report = pr_status::read(&key, &cancellation).map_err(failed)?;
            Ok(CommandOutput {
                command: "gh.pr_status",
                human: human(&report),
                data: serde_json::to_value(report).map_err(|error| failed(error.to_string()))?,
            })
        }
        GhCommand::IssueStatus {
            numbers,
            repository,
            hostname,
        } => {
            let (repository, numbers) =
                target(repository.as_deref(), &hostname, &numbers).map_err(failed)?;
            let report =
                issue_status::read(&repository, &numbers, &cancellation).map_err(failed)?;
            Ok(CommandOutput {
                command: "gh.issue_status",
                human: issues_human(&report),
                data: serde_json::to_value(report).map_err(|error| failed(error.to_string()))?,
            })
        }
    }
}

/// The one repository that `repository` or the links among `named` name, and
/// the numbers in it.
fn target(
    repository: Option<&str>,
    hostname: &str,
    named: &[Numbered],
) -> Result<(GitHubRepoKey, Vec<u64>), String> {
    let mut home = repository
        .map(|repository| repository_key(repository, hostname))
        .transpose()?;
    let mut numbers = Vec::with_capacity(named.len());
    for item in named {
        match item {
            Numbered::Number(number) => numbers.push(*number),
            Numbered::Link(key) => {
                let home = home.get_or_insert_with(|| key.repository.clone());
                if !home.same_repository(&key.repository) {
                    return Err(format!(
                        "{} is not in {}; read one repository at a time",
                        key.canonical(),
                        home.gh_selector()
                    ));
                }
                numbers.push(key.number);
            }
        }
    }
    let home = home.ok_or("Add -R OWNER/REPOSITORY, or give the link instead of the number")?;
    home.validate_plain().map_err(|error| error.to_string())?;
    Ok((home, numbers))
}

fn repository_key(repository: &str, hostname: &str) -> Result<GitHubRepoKey, String> {
    let (owner, name) = repository
        .split_once('/')
        .ok_or_else(|| format!("{repository} names no owner; use -R OWNER/REPOSITORY"))?;
    let url = url::Url::parse(&format!("https://{hostname}/"))
        .map_err(|_| "Use a valid GitHub hostname")?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Use a GitHub hostname without a path or credentials".into());
    }
    let key = GitHubRepoKey::new(
        url.host_str().ok_or("Missing GitHub hostname")?,
        url.port(),
        owner,
        name,
    )
    .map_err(|error| error.to_string())?;
    key.validate_plain().map_err(|error| error.to_string())?;
    Ok(key)
}

/// When running the command again reads GitHub again, `due` being in Unix
/// seconds.
fn next_read(due: u64) -> String {
    next_read_at(due, sessions::now_ms())
}

fn next_read_at(due: u64, now: u64) -> String {
    let due = due.saturating_mul(1000);
    if due < now.saturating_add(1000) {
        "\nRun this again to ask GitHub again".into()
    } else {
        // Rounded up to a whole minute, since sooner reads nothing.
        let shown = if due - now < 60_000 {
            due
        } else {
            due.saturating_add(59_999)
        };
        format!(
            "\nThis can ask GitHub again {}",
            format::relative_time(shown, now)
        )
    }
}

/// One line per number, under how many stand where. Of what others wrote, only
/// the titles are in it.
fn issues_human(report: &issue_status::Report) -> String {
    let mut counts = [
        (0, "finished"),
        (0, "open"),
        (0, "closed, no merged change named"),
        (0, "not found"),
        (0, "unknown"),
    ];
    for item in &report.items {
        let place = match item.answer.status {
            Status::Finished { .. } => 0,
            Status::Open => 1,
            Status::Closed { .. } => 2,
            Status::NotFound => 3,
            Status::Unknown { .. } => 4,
        };
        counts[place].0 += 1;
    }
    let counts = counts
        .iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, state)| format!("{count} {state}"))
        .collect::<Vec<_>>();
    let oldest = report
        .items
        .iter()
        .filter_map(|item| item.age_seconds)
        .max();
    let mut result = format!(
        "{}: {}{}",
        report.repository.gh_selector(),
        counts.join(" · "),
        oldest.map_or_else(String::new, |age| format!(
            " ({}, read up to {age}s ago)",
            report.source
        ))
    );
    for item in &report.items {
        result.push_str(&format!("\n#{} ", item.number));
        let Status::Unknown { error } = &item.answer.status else {
            result.push_str(&standing(&item.answer, &report.repository));
            continue;
        };
        result.push_str("unknown");
        // What stopped the whole read is said once, at the end.
        if report.error.as_ref() != Some(error) {
            result.push_str(&format!(": {}", printable(error)));
        }
        if let Some(last) = &item.last_read {
            result.push_str(&format!(
                "; {}, it was {}",
                format::relative_time(last.fetched_at.saturating_mul(1000), sessions::now_ms()),
                standing(&last.answer, &report.repository)
            ));
        }
    }
    if let Some(error) = &report.error {
        result.push_str(&format!("\nGitHub was not read: {}", printable(error)));
    }
    if let Some(due) = report.retry_at {
        result.push_str(&next_read(due));
    }
    result
}

/// Where an issue or pull request of `home` stands, and its title.
fn standing(answer: &Answer, home: &GitHubRepoKey) -> String {
    let change = |change: &PullRequestReference| {
        let repository = elsewhere(&change.repository, home).unwrap_or_default();
        let base = if change.base_is_default {
            String::new()
        } else {
            format!(" into {}", printable(&change.base))
        };
        format!("pull request {repository}#{}{base}", change.number)
    };
    let more = if answer.open_pull_requests_complete {
        ""
    } else {
        ", with more linked pull requests than were read"
    };
    let mut text: String = match (&answer.status, answer.kind) {
        (Status::Open, Some(Kind::PullRequest)) => "pull request, open".into(),
        (Status::Finished { finished_by }, Some(Kind::PullRequest)) => match finished_by {
            FinishedBy::PullRequest(merged) if !merged.base_is_default => {
                format!("pull request, merged into {}", printable(&merged.base))
            }
            _ => "pull request, merged".into(),
        },
        (Status::Closed { .. }, Some(Kind::PullRequest)) => {
            "pull request, closed without merging".into()
        }
        (Status::Open, _) => {
            // Merging into any but the default branch closes nothing.
            let (closing, linked): (Vec<_>, Vec<_>) = answer
                .open_pull_requests
                .iter()
                .partition(|change| change.base_is_default);
            let mut text = String::from("open");
            if !closing.is_empty() {
                let closing = closing.into_iter().map(change).collect::<Vec<_>>();
                text.push_str(&format!(", {} would close it", closing.join(" or ")));
            }
            if !linked.is_empty() {
                let linked = linked.into_iter().map(change).collect::<Vec<_>>();
                text.push_str(&format!("; linked to it: {}", linked.join(" and ")));
            }
            text.push_str(more);
            text
        }
        (Status::Finished { finished_by }, _) => match finished_by {
            FinishedBy::PullRequest(merged) => format!("finished by {}", change(merged)),
            FinishedBy::Commit {
                repository, sha, ..
            } => {
                let short = sha.get(..12).unwrap_or(sha);
                match elsewhere(repository, home) {
                    Some(repository) => format!("finished by commit {repository}@{short}"),
                    None => format!("finished by commit {short}"),
                }
            }
        },
        (Status::Closed { closed_as }, _) => {
            let closed = match closed_as {
                Some(IssueState::NotPlanned) => "closed as not planned",
                Some(IssueState::Duplicate) => "closed as a duplicate",
                // The work may have landed all the same.
                _ => "closed, but GitHub names no merged change that closed it; check the issue",
            };
            let linked = answer
                .linked_merged_pull_requests
                .iter()
                .map(change)
                .collect::<Vec<_>>();
            if linked.is_empty() {
                format!("{closed}{more}")
            } else {
                format!(
                    "{closed}; linked to it and merged: {}{more}",
                    linked.join(" and ")
                )
            }
        }
        (Status::NotFound, _) => "not found".into(),
        (Status::Unknown { .. }, _) => "unknown".into(),
    };
    if let Some(title) = answer.title.as_deref().and_then(format::shown) {
        text.push_str(&format!(": {title}"));
    }
    text
}

/// `repository`, unless it is `home`, where a number or commit needs no name.
fn elsewhere<'a>(repository: &'a str, home: &GitHubRepoKey) -> Option<&'a str> {
    (!repository.eq_ignore_ascii_case(&format!("{}/{}", home.owner, home.name)))
        .then_some(repository)
}

fn human(report: &pr_status::Report) -> String {
    let target = format!(
        "{} #{}",
        report.target.repository.gh_selector(),
        report.target.number
    );
    let age = report.age_seconds.map_or_else(
        || "no saved snapshot".into(),
        |age| format!("snapshot {age}s old"),
    );
    if let Some(error) = &report.error {
        return format!(
            "{target}: status unavailable ({age})\n{}{}",
            printable(error),
            report.retry_at.map_or_else(String::new, next_read)
        );
    }
    let Some(snapshot) = &report.snapshot else {
        return format!("{target}: status unavailable");
    };
    let pr = &snapshot.pull_request;
    let mut result = format!(
        "{target}: {}{}\n{}\nHead: {}\nChecks: {}{}{}\nReview: {} · Merge: {}\n{} ({}, {age})",
        pr.state,
        if pr.is_draft { " (draft)" } else { "" },
        format::visible(&pr.title),
        pr.head_ref_oid,
        if snapshot.is_rest_bootstrap() {
            "unknown (REST bootstrap read)"
        } else {
            snapshot.checks_state.as_deref().unwrap_or("none reported")
        },
        match snapshot.checks_passed {
            0 => String::new(),
            passed => format!(", {passed} passed"),
        },
        match (snapshot.checks_complete, snapshot.transport) {
            _ if snapshot.is_rest_bootstrap() => "",
            (true, _) => "",
            (false, pr_status::Transport::Graphql) => {
                " (first 100 contexts; aggregate includes all)"
            }
            (false, pr_status::Transport::Rest) => " (first 100 contexts; the rest unread)",
        },
        if snapshot.is_rest_bootstrap() {
            "unknown"
        } else if snapshot.transport == pr_status::Transport::Rest {
            "unknown (REST read while GraphQL is rate limited)"
        } else {
            pr.review_decision.as_deref().unwrap_or("none reported")
        },
        pr.merge_state_status.as_deref().unwrap_or(&pr.mergeable),
        pr.url,
        report.source
    );
    // The report counts passing checks and lists only the rest; each needs a
    // line, and a finished one its link, where its log is.
    for check in &snapshot.checks {
        let name = check["name"]
            .as_str()
            .or_else(|| check["context"].as_str())
            .and_then(format::shown)
            .unwrap_or_else(|| "Unnamed check".into());
        let state = check["conclusion"]
            .as_str()
            .filter(|value| !value.is_empty())
            .or_else(|| check["status"].as_str())
            .or_else(|| check["state"].as_str())
            .unwrap_or("unknown");
        result.push_str(&format!("\n  {state}: {name}"));
        let finished = if check["__typename"] == "StatusContext" {
            !matches!(check["state"].as_str(), Some("PENDING" | "EXPECTED"))
        } else {
            check["status"] == "COMPLETED"
        };
        if let Some(link) = check["detailsUrl"]
            .as_str()
            .or_else(|| check["targetUrl"].as_str())
            .filter(|_| finished)
        {
            result.push_str(&format!(" {}", printable(link)));
        }
        if let Some(description) = check["description"]
            .as_str()
            .filter(|_| finished)
            .and_then(format::shown)
        {
            result.push_str(&format!(" ({description})"));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_target_requires_no_discovery_and_rejects_ambiguous_selectors() {
        assert_eq!(
            repository_key("Owner/Repo", "GHE.EXAMPLE:8443")
                .unwrap()
                .gh_selector(),
            "ghe.example:8443/Owner/Repo"
        );
        for (repository, hostname) in [
            ("o/r/other", "github.com"),
            ("o/r", "user@github.com"),
            ("o/r", "github.com/private"),
        ] {
            assert!(repository_key(repository, hostname).is_err());
        }
        assert!(
            Cli::try_parse_from(["cagents", "gh", "pr-status", "2", "-R", "o/r", "--json"]).is_ok()
        );
        let command = Cli::try_parse_from(["cagents", "gh", "pr-status", "2", "-R", "o/r"])
            .unwrap()
            .command;
        assert!(!staged_command_requires_daemon(&command));
        assert!(!routes_to_staged_owner(&command));
    }

    #[test]
    fn repository_validation_rejects_url_metacharacters_and_accepts_github_names() {
        for repository in [
            "Owner/Repo",
            "Org_1.2-3/Repo_4.5-6",
            "octo-org/.github",
            "A0_.-z9/Z9-._a0.git",
        ] {
            assert!(
                repository_key(repository, "github.com").is_ok(),
                "{repository}"
            );
        }
        for repository in [
            "o/r?foo=bar",
            "o?foo=bar/r",
            "o/r#frag",
            "o#frag/r",
            "o/r%2f..",
            "o%20x/r",
            "o/r name",
            "o name/r",
            "o/r/extra",
            "./r",
            "../r",
            "o/.",
            "o/..",
        ] {
            assert!(
                repository_key(repository, "github.com").is_err(),
                "{repository}"
            );
        }
        for link in [
            "https://github.com/o/r%3Ffoo=bar/pull/7",
            "https://github.com/o/r%23frag/pull/7",
            "https://github.com/o/r%252f../pull/7",
            "https://github.com/o/r%20name/pull/7",
            "https://github.com/o%20name/r/issues/7",
        ] {
            let parsed = [link.parse::<Numbered>().unwrap()];
            assert!(target(None, "github.com", &parsed).is_err(), "{link}");
        }
    }

    #[test]
    fn issue_status_takes_many_numbers_of_a_named_repository() {
        let command = Cli::try_parse_from([
            "cagents",
            "gh",
            "issue-status",
            "2",
            "5",
            "-R",
            "o/r",
            "--json",
        ])
        .unwrap()
        .command;
        assert!(!staged_command_requires_daemon(&command));
        assert!(!routes_to_staged_owner(&command));
        assert!(matches!(
            command,
            TopCommand::Gh { command: GhCommand::IssueStatus { numbers, .. } } if numbers == [Numbered::Number(2), Numbered::Number(5)]
        ));
        for arguments in [&["-R", "o/r"][..], &["0", "-R", "o/r"]] {
            let arguments = ["cagents", "gh", "issue-status"]
                .iter()
                .chain(arguments)
                .copied();
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn a_link_names_its_repository_and_a_number_needs_one() {
        let named = |values: &[&str]| -> Vec<Numbered> {
            values.iter().map(|value| value.parse().unwrap()).collect()
        };
        let read = |repository, values: &[&str]| {
            target(repository, "github.com", &named(values))
                .map(|(home, numbers)| (home.gh_selector(), numbers))
        };
        let link = "https://github.com/Owner/Repo/pull/7";
        let home = "github.com/Owner/Repo".to_owned();
        assert_eq!(read(None, &[link]).unwrap(), (home.clone(), vec![7]));
        assert_eq!(
            read(
                None,
                &["#4", "https://github.com/owner/repo/issues/9", link]
            )
            .unwrap(),
            ("github.com/owner/repo".to_owned(), vec![4, 9, 7])
        );
        assert_eq!(read(Some("Owner/Repo"), &["4", link]).unwrap().0, home);
        assert!(
            read(None, &["4"])
                .unwrap_err()
                .contains("-R OWNER/REPOSITORY")
        );
        assert!(
            read(Some("o/r"), &[link])
                .unwrap_err()
                .contains("one repository at a time")
        );
        assert!(read(Some("repo"), &["4"]).unwrap_err().starts_with("repo "));
        assert_eq!(
            named(&[&format!("{link}/files#diff"), &format!("{link}?tab=checks")]),
            named(&[link, link])
        );
        for arguments in [["pr-status", link], ["issue-status", link]] {
            assert!(
                Cli::try_parse_from(["cagents", "gh"].iter().chain(&arguments).copied()).is_ok()
            );
        }
        for unread in [
            "0",
            "-1",
            "4294967296",
            "x",
            "https://github.com/Owner/Repo",
        ] {
            assert!(unread.parse::<Numbered>().is_err(), "{unread}");
        }
    }

    fn change(repository: &str, number: u64) -> serde_json::Value {
        serde_json::json!({"repository": repository, "number": number,
            "url": format!("https://github.com/{repository}/pull/{number}"),
            "base": "main", "base_is_default": true})
    }

    fn item(number: u64, answer: serde_json::Value) -> issue_status::Item {
        issue_status::Item {
            number,
            answer: serde_json::from_value(answer).unwrap(),
            fetched_at: Some(100),
            age_seconds: Some(number),
            last_read: None,
        }
    }

    #[test]
    fn issue_status_says_what_finished_each_and_never_concludes_from_a_failure() {
        let answer = |status: serde_json::Value,
                      kind: &str,
                      title: &str,
                      open: &[serde_json::Value],
                      complete: bool| {
            let mut answer = serde_json::json!({"kind": kind, "title": title,
                "url": "https://github.com/Owner/Repo/issues/1",
                "open_pull_requests": open, "linked_merged_pull_requests": [],
                "open_pull_requests_complete": complete});
            answer
                .as_object_mut()
                .unwrap()
                .extend(status.as_object().unwrap().clone());
            answer
        };
        let by =
            |by: serde_json::Value| serde_json::json!({"state": "finished", "finished_by": by});
        let merged = |repository: &str, number: u64| {
            let mut change = change(repository, number);
            change["kind"] = "pull_request".into();
            by(change)
        };
        let commit = by(
            serde_json::json!({"kind": "commit", "repository": "owner/repo",
            "sha": "0123456789abcdef", "url": "https://github.com/owner/repo/commit/0123456789abcdef"}),
        );
        let open = serde_json::json!({"state": "open"});
        let unknown = |number, error: &str| issue_status::Item {
            fetched_at: None,
            age_seconds: None,
            ..item(
                number,
                serde_json::json!({"state": "unknown", "error": error, "kind": null, "title": null,
                    "url": null, "open_pull_requests": [], "linked_merged_pull_requests": [],
                    "open_pull_requests_complete": false}),
            )
        };
        let into_release = |mut answer: serde_json::Value| {
            answer["finished_by"]["base"] = "release\u{1b}".into();
            answer["finished_by"]["base_is_default"] = false.into();
            answer
        };
        let linked = |mut answer: serde_json::Value| {
            answer["linked_merged_pull_requests"] =
                vec![change("Owner/Repo", 44), change("other/fork", 45)].into();
            answer
        };
        let closed =
            |closed_as: &str| serde_json::json!({"state": "closed", "closed_as": closed_as});
        let mut before = unknown(9, "GitHub is away");
        before.last_read = Some(issue_status::Read {
            answer: serde_json::from_value(answer(open.clone(), "issue", "Ninth", &[], true))
                .unwrap(),
            fetched_at: 0,
        });
        let mut report = issue_status::Report {
            repository: repository_key("Owner/Repo", "github.com").unwrap(),
            items: vec![
                item(
                    1,
                    answer(
                        merged("Owner/Repo", 40),
                        "issue",
                        "First\u{1b}[31m\u{202e}",
                        &[],
                        true,
                    ),
                ),
                item(
                    2,
                    answer(merged("other/fork", 41), "issue", "Second", &[], true),
                ),
                item(3, answer(commit, "issue", "Third", &[], true)),
                item(
                    4,
                    answer(merged("Owner/Repo", 4), "pull_request", "Fourth", &[], true),
                ),
                item(
                    5,
                    answer(
                        open,
                        "issue",
                        "Fifth",
                        &[change("Owner/Repo", 42), change("other/fork", 43)],
                        false,
                    ),
                ),
                item(
                    6,
                    answer(closed("not_planned"), "issue", "Sixth", &[], true),
                ),
                item(
                    7,
                    serde_json::json!({"state": "not_found", "kind": null, "title": null,
                    "url": null, "open_pull_requests": [], "linked_merged_pull_requests": [],
                    "open_pull_requests_complete": true}),
                ),
                unknown(8, "Something\u{1b} of its own"),
                before,
                item(
                    10,
                    linked(answer(closed("completed"), "issue", "Tenth", &[], true)),
                ),
                item(
                    11,
                    answer(closed("completed"), "issue", "Eleventh", &[], true),
                ),
                item(
                    12,
                    linked(answer(closed("duplicate"), "issue", "Twelfth", &[], false)),
                ),
                item(
                    13,
                    into_release(answer(
                        merged("Owner/Repo", 46),
                        "issue",
                        "Thirteenth",
                        &[],
                        true,
                    )),
                ),
                item(
                    14,
                    into_release(answer(
                        merged("Owner/Repo", 14),
                        "pull_request",
                        "Fourteenth",
                        &[],
                        true,
                    )),
                ),
            ],
            source: "network",
            outcome: "failed",
            error: Some("GitHub is away".into()),
            retry_at: Some(500),
        };
        let text = issues_human(&report);
        let lines = text.lines().collect::<Vec<_>>();
        assert_eq!(
            lines[..9],
            [
                "github.com/Owner/Repo: 6 finished · 1 open · 4 closed, no merged change named · \
                 1 not found · 2 unknown (network, read up to 14s ago)",
                "#1 finished by pull request #40: First [31m",
                "#2 finished by pull request other/fork#41: Second",
                "#3 finished by commit 0123456789ab: Third",
                "#4 pull request, merged: Fourth",
                "#5 open, pull request #42 or pull request other/fork#43 would close it, \
                 with more linked pull requests than were read: Fifth",
                "#6 closed as not planned: Sixth",
                "#7 not found",
                "#8 unknown: Something\\u{1b} of its own",
            ]
        );
        assert!(lines[9].starts_with("#9 unknown; "), "{}", lines[9]);
        assert!(
            lines[9].ends_with(" ago, it was open: Ninth"),
            "{}",
            lines[9]
        );
        assert_eq!(
            lines[10..],
            [
                "#10 closed, but GitHub names no merged change that closed it; check the issue; \
                 linked to it and merged: pull request #44 and pull request other/fork#45: Tenth",
                "#11 closed, but GitHub names no merged change that closed it; check the issue: \
                 Eleventh",
                "#12 closed as a duplicate; linked to it and merged: pull request #44 and pull \
                 request other/fork#45, with more linked pull requests than were read: Twelfth",
                "#13 finished by pull request #46 into release\\u{1b}: Thirteenth",
                "#14 pull request, merged into release\\u{1b}: Fourteenth",
                "GitHub was not read: GitHub is away",
                "Run this again to ask GitHub again",
            ]
        );
        let output = |report: &issue_status::Report| CommandOutput {
            command: "gh.issue_status",
            human: String::new(),
            data: serde_json::to_value(report).unwrap(),
        };
        let data = output(&report).data;
        assert_eq!(data["items"][0]["state"], "finished");
        assert_eq!(data["items"][0]["finished_by"]["number"], 40);
        assert_eq!(data["items"][8]["state"], "unknown");
        assert_eq!(data["items"][8]["last_read"]["state"], "open");
        assert_eq!(output(&report).exit_code(), ExitCode::from(4));
        report.outcome = "succeeded";
        assert_eq!(output(&report).exit_code(), ExitCode::SUCCESS);
    }

    #[test]
    fn only_a_pull_request_into_the_default_branch_would_close_an_open_issue() {
        let home = repository_key("Owner/Repo", "github.com").unwrap();
        let into_release = |number| {
            let mut change = change("Owner/Repo", number);
            change["base"] = "release".into();
            change["base_is_default"] = false.into();
            change
        };
        for (open, expected) in [
            (
                vec![into_release(42)],
                "open; linked to it: pull request #42 into release: Bug",
            ),
            (
                vec![into_release(42), change("Owner/Repo", 43), into_release(44)],
                "open, pull request #43 would close it; linked to it: pull request #42 into \
                 release and pull request #44 into release: Bug",
            ),
        ] {
            let answer: Answer = serde_json::from_value(serde_json::json!({
                "state": "open", "kind": "issue", "title": "Bug",
                "url": "https://github.com/Owner/Repo/issues/1",
                "open_pull_requests": open, "linked_merged_pull_requests": [],
                "open_pull_requests_complete": true}))
            .unwrap();
            assert_eq!(standing(&answer, &home), expected);
        }
    }

    #[test]
    fn human_status_counts_passing_checks_and_links_finished_failures() {
        let key =
            PullRequestKey::new(repository_key("Owner/Repo", "github.com").unwrap(), 7).unwrap();
        let link = "https://github.com/Owner/Repo/actions/runs/1/job/2";
        let pull_request = serde_json::from_value(serde_json::json!({
            "number":7,"title":"Fix\u{1b} \u{202e}it","url":"https://github.com/Owner/Repo/pull/7","state":"OPEN",
            "isDraft":false,"headRefName":"fix","headRefOid":"a".repeat(40),"baseRefName":"main",
            "mergeable":"MERGEABLE","mergeStateStatus":"BLOCKED","reviewDecision":null,
            "updatedAt":"2026-11-09T00:00:00Z"}))
        .unwrap();
        let checks = vec![
            serde_json::json!({"__typename":"CheckRun","name":"Contract structure","status":"COMPLETED","conclusion":"SUCCESS"}),
            serde_json::json!({"__typename":"CheckRun","name":"Formatting","status":"COMPLETED","conclusion":"SUCCESS"}),
            serde_json::json!({"__typename":"CheckRun","name":"Suites (tooling)","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":link}),
            serde_json::json!({"__typename":"CheckRun","name":"Script contracts","status":"IN_PROGRESS","conclusion":null,"detailsUrl":link}),
            serde_json::json!({"__typename":"StatusContext","context":"li\u{202e}nt","state":"ERROR","targetUrl":link,"description":"Lint\u{9b}crashed"}),
            serde_json::json!({"__typename":"StatusContext","context":"deploy","state":"PENDING","targetUrl":link,"description":"Waiting"}),
        ];
        let mut report = pr_status::Report {
            target: key,
            fetched_at: Some(100),
            age_seconds: Some(5),
            stale: false,
            source: "cache",
            snapshot: Some(pr_status::ReportedSnapshot::new(pr_status::Snapshot {
                pull_request,
                checks_state: Some("FAILURE".into()),
                checks,
                checks_complete: true,
                primary_cost: Some(1),
                transport: pr_status::Transport::Graphql,
            })),
            error: None,
            retry_at: None,
            outcome: "succeeded",
            limitations: Vec::new(),
        };
        assert_eq!(
            human(&report),
            format!(
                "github.com/Owner/Repo #7: OPEN\nFix it\nHead: {}\nChecks: FAILURE, 2 passed\n\
                 Review: none reported · Merge: BLOCKED\nhttps://github.com/Owner/Repo/pull/7 (cache, snapshot 5s old)\n  \
                 FAILURE: Suites (tooling) {link}\n  IN_PROGRESS: Script contracts\n  \
                 ERROR: lint {link} (Lint crashed)\n  PENDING: deploy",
                "a".repeat(40)
            )
        );
        report.error = Some("GitHub is away\u{1b}[2J".into());
        assert_eq!(
            human(&report),
            "github.com/Owner/Repo #7: status unavailable (snapshot 5s old)\n\
             GitHub is away\\u{1b}[2J"
        );
    }

    #[test]
    fn pr_status_retry_formats_human_readable_wait_without_raw_epoch() {
        let now_secs = 1_800_000_000_u64;
        let now_ms = now_secs * 1000;
        assert_eq!(
            next_read_at(500, now_ms),
            "\nRun this again to ask GitHub again"
        );
        assert_eq!(
            next_read_at(now_secs, now_ms),
            "\nRun this again to ask GitHub again"
        );
        assert_eq!(
            next_read_at(now_secs + 30, now_ms),
            "\nThis can ask GitHub again in 30 sec"
        );
        assert_eq!(
            next_read_at(now_secs + 60, now_ms),
            "\nThis can ask GitHub again in 1 min"
        );
        assert_eq!(
            next_read_at(now_secs + 61, now_ms),
            "\nThis can ask GitHub again in 2 min"
        );
        assert_eq!(
            next_read_at(now_secs + 120, now_ms),
            "\nThis can ask GitHub again in 2 min"
        );
        assert_eq!(
            next_read_at(now_secs + 7_200, now_ms),
            "\nThis can ask GitHub again in 2 hr"
        );
        assert!(next_read_at(u64::MAX, now_ms).starts_with("\nThis can ask GitHub again in "));

        let key =
            PullRequestKey::new(repository_key("Owner/Repo", "github.com").unwrap(), 7).unwrap();
        let due = (sessions::now_ms() / 1000).saturating_add(120);
        let mut report = pr_status::Report {
            target: key,
            fetched_at: None,
            age_seconds: None,
            stale: true,
            source: "network",
            snapshot: None,
            error: Some("GitHub is away".into()),
            retry_at: Some(due),
            outcome: "failed",
            limitations: Vec::new(),
        };
        let text = human(&report);
        assert!(
            text.starts_with(
                "github.com/Owner/Repo #7: status unavailable (no saved snapshot)\n\
                 GitHub is away\nThis can ask GitHub again in "
            ),
            "{text}"
        );
        assert!(!text.contains("Unix timestamp"), "{text}");
        assert!(!text.contains(&due.to_string()), "{text}");
        // JSON keeps the numeric Unix timestamp unchanged.
        assert_eq!(serde_json::to_value(&report).unwrap()["retry_at"], due);

        report.retry_at = Some(500);
        assert_eq!(
            human(&report),
            "github.com/Owner/Repo #7: status unavailable (no saved snapshot)\n\
             GitHub is away\n\
             Run this again to ask GitHub again"
        );
    }
}
