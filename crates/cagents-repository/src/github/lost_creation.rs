//! What became of a pull request GitHub was asked to create and never said it
//! had: its branch's pull requests say.
//!
//! GitHub has at most one open pull request from a branch into another. It
//! would still make a second one once the first was merged or closed, or the
//! person chose other branches, so the first is looked for before anything is
//! sent again.
use super::*;

/// How long GitHub gets to list one it just created, before each read.
#[cfg(not(test))]
const LISTED_WITHIN: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(5)];
#[cfg(test)]
const LISTED_WITHIN: [Duration; 2] = [Duration::ZERO; 2];

/// How long GitHub gets to answer a read.
const READ_WITHIN: Duration = Duration::from_secs(15);

/// How far this computer's clock may be ahead of GitHub's, in seconds.
const CLOCKS_DIFFER: u64 = 60;

/// How many of the branch's pull requests are read, newest first.
const RECENT: usize = 10;

impl PullRequest {
    /// Whether this is from `head`, as gh takes it, into `base`.
    pub fn is_between(&self, head: &str, base: &str) -> bool {
        let (owner, branch) = match head.split_once(':') {
            Some((owner, branch)) => (Some(owner), branch),
            None => (None, head),
        };
        // A head that is gone leaves no owner to tell it by.
        let from_owner = owner
            .zip(self.head_repository_owner.as_ref())
            .is_none_or(|(owner, head)| head.login.eq_ignore_ascii_case(owner));
        from_owner && self.head_ref_name == branch && self.base_ref_name == base
    }

    /// Whether this says what was written as `title` and `body`. GitHub may
    /// end lines and the text itself differently.
    pub fn says(&self, title: &str, body: &str) -> bool {
        self.title.trim() == title.trim()
            && self
                .body
                .as_deref()
                .is_some_and(|said| said.trim_end().lines().eq(body.trim_end().lines()))
    }
}

/// A pull request GitHub was asked to create and never answered for, as the
/// window that asked remembers it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UnansweredCreation {
    /// When, in Unix seconds. An older window didn't keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at: Option<u64>,
    /// The head it was asked for, which the person may change afterwards. An
    /// older window didn't keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// What `earlier`, which GitHub never answered for, made, if it is there:
    /// `request` itself, or another one the person has to see before sending
    /// theirs. The error is why GitHub couldn't be read, so `request` may not
    /// be sent.
    pub(super) fn earlier_creation(
        &self,
        request: &CreatePullRequestRequest,
        earlier: &UnansweredCreation,
        cancellation: &CancellationToken,
    ) -> Result<Option<PullRequestCreationOutcome>, ProcessFailure> {
        // One sent again from another head may have been lost as well.
        let mut heads = vec![earlier.head.as_deref().unwrap_or(&request.head)];
        if heads[0] != request.head {
            heads.push(&request.head);
        }
        let mut listed = Vec::new();
        for head in heads {
            listed.extend(
                self.branch_pull_requests(&request.repository, head, cancellation)
                    .map_err(|error| self.unread(&error))?,
            );
        }
        if let Some(index) = listed
            .iter()
            .position(|listed| is_open(listed) && is_as_asked(listed, request))
        {
            return Ok(created(listed.swap_remove(index)));
        }
        // Sent before it was changed here, or merged or closed since. Without
        // a time, only one that says the same can be told from older ones.
        let found = listed.into_iter().find(|listed| match earlier.sent_at {
            Some(sent_at) => made_since(listed, sent_at),
            None => listed.says(&request.title, &request.body),
        });
        Ok(found.map(|found| PullRequestCreationOutcome::NotCreated {
            failure: crate::process::process_failure(
                &CommandSpec::new(&self.gh),
                ProcessFailureKind::Io,
                "GitHub made this one since the last try, whose answer was lost.",
                false,
            ),
            existing: Some(Box::new(found)),
        }))
    }

    /// What became of `request`, sent at `sent_at` in Unix seconds and lost
    /// with `failure`: at most two reads, and still unknown if the last fails.
    pub(super) fn settle_creation(
        &self,
        request: &CreatePullRequestRequest,
        sent_at: u64,
        failure: ProcessFailure,
        cancellation: &CancellationToken,
    ) -> PullRequestCreationOutcome {
        let mut read = false;
        for wait in LISTED_WITHIN {
            if cancellation.is_cancelled() {
                return PullRequestCreationOutcome::OutcomeUnknown { failure };
            }
            std::thread::sleep(wait);
            let Ok(mut listed) =
                self.branch_pull_requests(&request.repository, &request.head, cancellation)
            else {
                read = false;
                continue;
            };
            read = true;
            let made = listed.iter().position(|listed| {
                is_as_asked(listed, request) && (is_open(listed) || made_since(listed, sent_at))
            });
            if let Some(made) = made.and_then(|made| created(listed.swap_remove(made))) {
                return made;
            }
            // Another one is open, so GitHub refused this one.
            let open = listed
                .into_iter()
                .find(|listed| is_open(listed) && listed.base_ref_name == request.base);
            if let Some(open) = open {
                return PullRequestCreationOutcome::NotCreated {
                    failure,
                    existing: Some(Box::new(open)),
                };
            }
        }
        if read {
            PullRequestCreationOutcome::NotCreated {
                failure,
                existing: None,
            }
        } else {
            PullRequestCreationOutcome::OutcomeUnknown { failure }
        }
    }

    /// The newest pull requests from the branch `head`, open or not.
    fn branch_pull_requests(
        &self,
        repository: &GitHubRepoKey,
        head: &str,
        cancellation: &CancellationToken,
    ) -> Result<Vec<PullRequest>, GitHubError> {
        // As gh takes it: of a fork's owner, or the repository's own.
        let (owner, branch) = head.split_once(':').unwrap_or((&repository.owner, head));
        let query = format!(
            "query CagentsCreatedPullRequest($owner:String!,$name:String!,$head:String!){{repository(owner:$owner,name:$name){{pullRequests(headRefName:$head,first:{RECENT},orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{{} body {}}}}}}}}}",
            branch_heads::ROW_FIELDS,
            branch_heads::HEAD_CHECKS,
        );
        let asked_at = polling::now();
        let data = self.graphql_within(
            repository,
            &query,
            vec![
                ("owner", repository.owner.as_str().into()),
                ("name", repository.name.as_str().into()),
                ("head", branch.into()),
            ],
            Some(READ_WITHIN),
            cancellation,
        )?;
        let nodes = data
            .pointer("/repository/pullRequests/nodes")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                GitHubError::Inspection("GitHub returned no pull requests of the branch.".into())
            })?;
        let mut listed = Vec::with_capacity(nodes.len());
        for node in nodes {
            let pull_request = branch_heads::decode_branch_pull_request(node.clone(), repository)?;
            // A head that is gone leaves no owner to tell it by.
            let from_owner = (pull_request.head_repository_owner.as_ref())
                .is_none_or(|head| head.login.eq_ignore_ascii_case(owner));
            if from_owner {
                listed.push(pull_request);
            }
        }
        record_discovered_pull_requests(repository, &listed, asked_at, cancellation);
        Ok(listed)
    }

    /// `error` of a read, which says as gh does that it isn't signed in.
    fn unread(&self, error: &GitHubError) -> ProcessFailure {
        match error {
            GitHubError::Process(failure) => failure.clone(),
            GitHubError::AuthenticationRequired { failure, .. } => ProcessFailure {
                exit_code: Some(4),
                ..(**failure).clone()
            },
            error => crate::process::process_failure(
                &CommandSpec::new(&self.gh),
                ProcessFailureKind::Io,
                &error.reported_detail(),
                true,
            ),
        }
    }
}

fn is_open(pull_request: &PullRequest) -> bool {
    pull_request.state.0 == "OPEN"
}

/// Whether `listed`, from the repository or fork of its head, is what `request`
/// asks for.
fn is_as_asked(listed: &PullRequest, request: &CreatePullRequestRequest) -> bool {
    listed.is_between(&request.head, &request.base) && listed.says(&request.title, &request.body)
}

/// Whether GitHub made `listed` at `sent_at`, in Unix seconds, or later.
fn made_since(listed: &PullRequest, sent_at: u64) -> bool {
    (listed.created_at.as_deref())
        .and_then(crate::timestamp::parse_rfc3339)
        .and_then(|at| u64::try_from(at).ok())
        .is_some_and(|at| at.saturating_add(CLOCKS_DIFFER) >= sent_at)
}

/// `made` as the answer that was lost would have told of it.
fn created(made: PullRequest) -> Option<PullRequestCreationOutcome> {
    Some(PullRequestCreationOutcome::Created {
        key: PullRequestKey::from_url(made.url.as_str()).ok()?,
        url: made.url.clone(),
        pull_request: Some(Box::new(made)),
        normalization_warning: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A forge whose branch has `listed`, and which answers each creation and
    /// read in turn.
    struct Forge {
        creations: Mutex<Vec<Result<ProcessOutput, ProcessFailure>>>,
        reads: Mutex<Vec<Result<Vec<serde_json::Value>, &'static str>>>,
        asked: Mutex<Vec<&'static str>>,
    }

    fn output(success: bool, stdout: String, stderr: &str) -> ProcessOutput {
        ProcessOutput {
            exit_code: Some(i32::from(!success)),
            signal: None,
            success,
            stdout: stdout.into_bytes(),
            stderr: stderr.into(),
        }
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments: Vec<_> = (command.arguments.iter())
                .map(|argument| argument.to_string_lossy())
                .collect();
            if arguments[0] == "pr" {
                assert_eq!(arguments[1], "create");
                self.asked.lock().unwrap().push("create");
                return self.creations.lock().unwrap().remove(0);
            }
            self.asked.lock().unwrap().push("read");
            let head = (arguments.iter().find_map(|it| it.strip_prefix("head="))).unwrap();
            Ok(match self.reads.lock().unwrap().remove(0) {
                Ok(mut nodes) => {
                    nodes.retain(|node| node["headRefName"] == head);
                    let data = serde_json::json!({
                        "repository": {"pullRequests": {"nodes": nodes}},
                    });
                    let answer = serde_json::json!({ "data": data });
                    output(true, answer.to_string(), "")
                }
                Err(why) => output(false, String::new(), why),
            })
        }
    }

    /// Each test has a host of its own, as a failed read backs off its host.
    fn request(host: &str) -> CreatePullRequestRequest {
        CreatePullRequestRequest {
            repository: GitHubRepoKey::new(host, None, "owner", "repo").unwrap(),
            base: "main".into(),
            head: "feature".into(),
            title: "Start faster".into(),
            body: "One.\nTwo.\n".into(),
            draft: false,
            labels: Vec::new(),
            reviewers: Vec::new(),
            unanswered: None,
        }
    }

    fn listed(host: &str, number: u64, state: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number, "title": "Start faster", "body": "One.\r\nTwo.", "state": state,
            "headRefName": "feature", "headRefOid": "a", "baseRefName": "main",
            "createdAt": "2026-10-13T12:00:00Z", "updatedAt": "2026-10-13T12:00:00Z",
            "url": format!("https://{host}/owner/repo/pull/{number}"),
            "headRepository": {"name": "repo", "owner": {"login": "owner"}},
        })
    }

    /// When `listed` was created, in Unix seconds.
    const CREATED: u64 = 1_791_892_800;

    fn lost() -> Result<ProcessOutput, ProcessFailure> {
        Ok(output(false, String::new(), "connection reset by peer"))
    }

    fn create(
        request: &CreatePullRequestRequest,
        creations: Vec<Result<ProcessOutput, ProcessFailure>>,
        reads: Vec<Result<Vec<serde_json::Value>, &'static str>>,
    ) -> (PullRequestCreationOutcome, Vec<&'static str>) {
        let forge = Arc::new(Forge {
            creations: Mutex::new(creations),
            reads: Mutex::new(reads),
            asked: Mutex::default(),
        });
        let outcome = polling::with_scope("lost-creation", || {
            GitHubService::new("gh", forge.clone())
                .create(request, &CancellationToken::new())
                .unwrap()
        });
        let asked = forge.asked.lock().unwrap().clone();
        (outcome, asked)
    }

    fn made(outcome: &PullRequestCreationOutcome) -> Option<u64> {
        match outcome {
            PullRequestCreationOutcome::Created { key, .. } => Some(key.number),
            _ => None,
        }
    }

    #[test]
    fn a_lost_creation_is_found_even_if_github_lists_it_late() {
        let host = "lost-late.invalid";
        let (outcome, asked) = create(
            &request(host),
            vec![lost()],
            vec![Ok(vec![]), Ok(vec![listed(host, 7, "OPEN")])],
        );
        assert_eq!(made(&outcome), Some(7), "{outcome:?}");
        assert_eq!(asked, ["create", "read", "read"]);
    }

    #[test]
    fn a_creation_github_never_got_made_nothing() {
        let host = "lost-never.invalid";
        // One merged long before, with the same text, isn't it.
        let old = || Ok(vec![listed(host, 3, "MERGED")]);
        let (outcome, asked) = create(&request(host), vec![lost()], vec![old(), old()]);
        assert!(
            matches!(
                outcome,
                PullRequestCreationOutcome::NotCreated { existing: None, .. }
            ),
            "{outcome:?}"
        );
        assert_eq!(asked, ["create", "read", "read"]);
    }

    #[test]
    fn another_open_one_from_the_branch_is_not_taken_for_it() {
        let host = "lost-other.invalid";
        let mut other = listed(host, 8, "OPEN");
        other["title"] = "Someone else's".into();
        let mut fork = listed(host, 9, "OPEN");
        fork["headRepository"]["owner"]["login"] = "fork".into();
        let (outcome, asked) = create(&request(host), vec![lost()], vec![Ok(vec![fork, other])]);
        match outcome {
            PullRequestCreationOutcome::NotCreated {
                existing: Some(existing),
                ..
            } => assert_eq!(existing.number, 8),
            other => panic!("{other:?}"),
        }
        assert_eq!(asked, ["create", "read"]);
    }

    #[test]
    fn only_a_forge_that_cant_be_read_leaves_it_unknown() {
        let host = "lost-unread.invalid";
        let failed = || Err("HTTP 502");
        let (outcome, asked) = create(&request(host), vec![lost()], vec![failed(), failed()]);
        match outcome {
            PullRequestCreationOutcome::OutcomeUnknown { failure } => {
                assert!(failure.stderr.starts_with(b"connection reset"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(asked.first(), Some(&"create"));
        assert!(asked[1..].iter().all(|asked| *asked == "read"), "{asked:?}");
    }

    /// `request` sent again, `after` seconds after GitHub made `listed`.
    fn again(host: &str, after: Option<u64>) -> CreatePullRequestRequest {
        CreatePullRequestRequest {
            unanswered: Some(UnansweredCreation {
                sent_at: after.map(|after| CREATED + after),
                head: after.map(|_| "feature".into()),
            }),
            ..request(host)
        }
    }

    /// The one that was there, where nothing was sent.
    fn shown(outcome: &PullRequestCreationOutcome) -> Option<u64> {
        match outcome {
            PullRequestCreationOutcome::NotCreated {
                existing: Some(existing),
                ..
            } => Some(existing.number),
            _ => None,
        }
    }

    #[test]
    fn one_sent_before_is_looked_for_and_not_made_twice() {
        let host = "lost-before.invalid";
        let found = |request: &CreatePullRequestRequest, state| {
            let (outcome, asked) = create(request, vec![], vec![Ok(vec![listed(host, 7, state)])]);
            assert_eq!(asked, ["read"]);
            outcome
        };
        for after in [Some(CLOCKS_DIFFER), None] {
            let same = again(host, after);
            assert_eq!(made(&found(&same, "OPEN")), Some(7));
            // GitHub wouldn't refuse a second one, which may be wanted.
            assert_eq!(shown(&found(&same, "MERGED")), Some(7));
        }
        // Changed since it was sent: the title, the base and the head.
        let sent = again(host, Some(0));
        for changed in [
            CreatePullRequestRequest {
                title: "Start much faster".into(),
                ..sent.clone()
            },
            CreatePullRequestRequest {
                base: "next".into(),
                ..sent.clone()
            },
        ] {
            assert_eq!(shown(&found(&changed, "OPEN")), Some(7));
        }
        // Both heads may have been sent by now.
        let moved = CreatePullRequestRequest {
            head: "other".into(),
            ..sent
        };
        let mut second = listed(host, 8, "OPEN");
        second["headRefName"] = "other".into();
        let reads = vec![Ok(vec![listed(host, 7, "OPEN")]), Ok(vec![second])];
        let (outcome, asked) = create(&moved, vec![], reads);
        assert_eq!(asked, ["read", "read"]);
        assert_eq!(made(&outcome), Some(8), "{outcome:?}");
        let (outcome, _) = create(
            &moved,
            vec![],
            vec![Ok(vec![listed(host, 7, "OPEN")]), Ok(vec![])],
        );
        assert_eq!(shown(&outcome), Some(7));
        // A fork's branch of the same name isn't the one it was made from.
        let forked = CreatePullRequestRequest {
            head: "fork:feature".into(),
            ..moved
        };
        let first = || Ok(vec![listed(host, 7, "OPEN")]);
        let (outcome, _) = create(&forked, vec![], vec![first(), first()]);
        assert_eq!(shown(&outcome), Some(7));
    }

    #[test]
    fn nothing_is_sent_again_while_github_cant_be_read() {
        let (outcome, asked) = create(
            &again("lost-still.invalid", Some(0)),
            vec![],
            vec![Err("HTTP 502")],
        );
        assert!(
            matches!(outcome, PullRequestCreationOutcome::OutcomeUnknown { .. }),
            "{outcome:?}"
        );
        assert_eq!(asked, ["read"]);
    }

    /// One merged or closed before that isn't it, so it is created.
    #[test]
    fn one_sent_before_that_isnt_there_is_created() {
        let host = "lost-again.invalid";
        let refused = Ok(output(
            false,
            String::new(),
            "pull request create failed: GraphQL: No commits between main and feature (createPullRequest)",
        ));
        let (outcome, asked) = create(
            &again(host, Some(CLOCKS_DIFFER + 1)),
            vec![refused],
            vec![Ok(vec![listed(host, 7, "CLOSED")])],
        );
        assert!(
            matches!(
                outcome,
                PullRequestCreationOutcome::NotCreated { existing: None, .. }
            ),
            "{outcome:?}"
        );
        assert_eq!(asked, ["read", "create"]);
    }
}
