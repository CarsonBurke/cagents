//! One small request detects revision/conversation changes and refreshes viewed marks.
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewRefresh {
    pub context: ReviewContext,
    pub files: PullRequestFilePage,
    pub metadata: Option<PullRequest>,
    /// The reviews that ask for changes, which GitHub's own answer may leave
    /// out. `None` when they couldn't all be read. Another computer's answer
    /// carries none.
    #[serde(skip)]
    pub objections: Option<Vec<Objection>>,
    /// Whether it can be merged, and what stands against that. `None` where
    /// GitHub didn't say. Another computer's answer carries none.
    #[serde(skip)]
    pub merging: Option<merging::Standing>,
}
impl<E: ProcessExecutor> GitHubService<E> {
    pub(super) fn review_refresh_snapshot(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<ReviewRefresh, GitHubError> {
        key.validate()?;
        let query = "query($owner:String!,$name:String!,$number:Int!){viewer{login} repository(owner:$owner,name:$name){...MergesWith pullRequest(number:$number){id number title body state isDraft headRefName headRefOid baseRefName baseRefOid author{login} updatedAt url reviewDecision viewerDidAuthor reviews(first:10,states:[PENDING]){nodes{id author{login} commit{oid} comments{totalCount}} pageInfo{hasNextPage endCursor}} files(first:100){nodes{path additions deletions changeType viewerViewedState} pageInfo{hasNextPage endCursor}} ...Reviewed ...Mergeable}}}";
        let query = format!("{query} {} {}", objections::FRAGMENT, merging::fragments());
        let started_at = polling::now();
        let data = self.graphql(
            &key.repository,
            &query,
            Self::pull_request_variables(key),
            cancellation,
        )?;
        let pr = data.pointer("/repository/pullRequest").ok_or_else(|| {
            GitHubError::Inspection("GitHub returned no pull request refresh".into())
        })?;
        let viewer: GitHubActor = decode_value(&data["viewer"])?;
        let page: ReviewContextPage = decode_value(pr)?;
        let pending = page
            .reviews
            .nodes
            .into_iter()
            .find(|review| {
                review
                    .author
                    .as_ref()
                    .is_some_and(|author| author.login == viewer.login)
            })
            .map(|review| PendingReview {
                id: review.id,
                comment_count: review.comments.total_count,
                commit_oid: review.commit.map(|commit| commit.oid),
            });
        let context = ReviewContext {
            pull_request_id: page.id,
            head_oid: page.head_ref_oid,
            base_oid: page.base_ref_oid,
            viewer: viewer.login,
            viewer_is_author: page.viewer_did_author,
            pending,
        };
        let connection: Connection<PullRequestFile> = decode_value(&pr["files"])?;
        let cursor = connection
            .page_info
            .has_next_page
            .then(|| next_cursor(&connection.page_info, None))
            .transpose()?;
        let metadata: PullRequest = decode_value(pr)?;
        validate_pull_request(&metadata, &key.repository)?;
        super::record_discovered_pull_requests(
            &key.repository,
            [&metadata],
            started_at,
            cancellation,
        );
        let objections = self.standing_objections(key, pr, cancellation).ok();
        Ok(ReviewRefresh {
            merging: merging::Standing::read(
                &data["repository"],
                &key.repository,
                objections.as_deref(),
                super::sidebar::unix_ms(),
            ),
            files: PullRequestFilePage {
                files: connection.nodes,
                next_cursor: cursor,
                pull_request_id: context.pull_request_id.clone(),
                head_oid: context.head_oid.clone(),
                base_oid: context.base_oid.clone(),
                viewer: context.viewer.clone(),
            },
            context,
            metadata: Some(metadata),
            objections,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct OneCall {
        calls: std::sync::atomic::AtomicUsize,
    }
    impl ProcessExecutor for OneCall {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            assert!(command.arguments.iter().any(|arg| arg == "--include"));
            let body = serde_json::json!({"data":{"viewer":{"login":"reviewer"},"repository":{"pullRequest":{
                "latestOpinionatedReviews":{"nodes":[{"id":"PRR_1","state":"CHANGES_REQUESTED","author":{"login":"ann"},"commit":{"oid":"a".repeat(40)}}],"pageInfo":{"hasNextPage":false,"endCursor":null}},
                "recorded":{"nodes":[],"pageInfo":{"hasPreviousPage":false,"startCursor":null}},
                "history":{"nodes":[{"commit":{"oid":"a".repeat(40)}}]},
                "id":"PR_1","number":1,"title":"Review","state":"OPEN","headRefName":"feature","headRefOid":"a".repeat(40),"baseRefName":"main","baseRefOid":"b".repeat(40),"updatedAt":"2026-10-14T00:00:00Z","url":"https://refresh-test.invalid/o/r/pull/1","viewerDidAuthor":false,
                "reviews":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}},
                "files":{"nodes":[{"path":"file.rs","viewerViewedState":"VIEWED"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}
            }}}});
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: format!("HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 4000\r\n\r\n{body}")
                    .into_bytes(),
                stderr: vec![],
            })
        }
    }
    #[test]
    fn refresh_context_viewed_marks_and_freshness_share_one_graphql_request() {
        let executor = Arc::new(OneCall {
            calls: Default::default(),
        });
        let service = GitHubService::new("gh", executor.clone());
        let key = PullRequestKey::new(
            GitHubRepoKey::new("refresh-test.invalid", None, "o", "r").unwrap(),
            1,
        )
        .unwrap();
        let refresh = service
            .review_refresh_snapshot(&key, &CancellationToken::new())
            .unwrap();
        assert_eq!(executor.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(refresh.context.viewer, "reviewer");
        assert_eq!(
            refresh.files.files[0].viewer_viewed_state,
            FileViewedState::Viewed
        );
        assert_eq!(refresh.metadata.unwrap().updated_at, "2026-10-14T00:00:00Z");
        assert_eq!(
            asked_for_changes(&refresh.objections.unwrap()),
            "ann asked for changes at aaaaaaaaaaaa"
        );

        // Verify review_refresh_snapshot warmed the shared numbered-items cache so
        // a second process resolves PR #1 without making any GitHub request.
        struct NoCall;
        impl ProcessExecutor for NoCall {
            fn execute(
                &self,
                _command: &CommandSpec,
                _cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                panic!("expected shared numbered-items cache hit after review_refresh_snapshot");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        struct Restore(Option<std::path::PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = polling::set_test_shared_root(self.0.take());
            }
        }
        let _guard = Restore(polling::set_test_shared_root(Some(
            dir.path().join("gh-shared"),
        )));
        let _ = service
            .review_refresh_snapshot(&key, &CancellationToken::new())
            .unwrap();
        let reader = GitHubService::new("gh", Arc::new(NoCall));
        let (items, failure) = reader.view_numbered(
            &key.repository,
            &[1],
            std::time::Duration::from_secs(5),
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert!(matches!(
            &items[0],
            numbered::Numbered::PullRequest(pr) if pr.number == 1 && pr.title == "Review"
        ));
    }
}
