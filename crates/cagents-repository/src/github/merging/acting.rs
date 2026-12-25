//! The daemon's part: the question, and the merge.

use super::*;
use crate::github::Reading;
use std::thread;

/// How often GitHub is asked again whether a pull request can be merged, which
/// a first read may only set it to working out.
const SETTLE_READS: usize = 4;
#[cfg(not(test))]
const SETTLE: Duration = Duration::from_secs(2);
#[cfg(test)]
const SETTLE: Duration = Duration::ZERO;

impl MergeMethod {
    fn to_github(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Squash => "SQUASH",
            Self::Rebase => "REBASE",
        }
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Answers `request` for the person, or for an agent with Full approvals.
    /// Whoever calls it has made sure that it is theirs.
    /// `asked` is when it was asked for, from which [`SEND_WITHIN`] counts.
    pub fn merging(
        &self,
        request: Request,
        asked: Instant,
        cancellation: &CancellationToken,
    ) -> Reply {
        match request {
            Request::Ask(asked) => self
                .merge_question(&asked, cancellation)
                .map(|question| Reply::Question(Box::new(question))),
            Request::Merge(confirmed) => {
                self.merge_confirmed(&confirmed, asked + SEND_WITHIN, cancellation)
            }
        }
        .unwrap_or_else(|error| Reply::Failed(error.reported_detail()))
    }

    fn merge_question(
        &self,
        asked: &Asked,
        cancellation: &CancellationToken,
    ) -> Result<Question, GitHubError> {
        let key = &asked.pull_request;
        let (pull_request, id, mut standing, read) = self.settled(key, cancellation)?;
        if (asked.shown.as_ref()).is_some_and(|shown| *shown != standing.head) {
            standing
                .against
                .insert(0, Against::NewCommits(standing.head.clone()));
        }
        let proposed = match (&standing.held, standing.methods.first()) {
            (None, Some(method)) if method.makes_a_commit() => {
                Some(self.proposed_message(&key.repository, &id, *method, cancellation)?)
            }
            _ => None,
        };
        let mut left_out = Vec::new();
        let message = proposed.map(|message| {
            let (body, lines) = ai_credit::left_out(&message.body);
            left_out = lines;
            MergeMessage { body, ..message }
        });
        Ok(Question {
            pull_request,
            read,
            standing,
            message,
            left_out,
        })
    }

    /// The pull request, its ID and where it stands, once GitHub knows whether
    /// it can be merged or has had a few seconds to work it out.
    fn settled(
        &self,
        key: &PullRequestKey,
        cancellation: &CancellationToken,
    ) -> Result<(PullRequest, String, Standing, Option<Read>), GitHubError> {
        let unsaid =
            || GitHubError::Inspection("GitHub didn't say whether it can be merged".into());
        for left in (0..SETTLE_READS).rev() {
            let reading = Reading::start();
            let refresh = self.review_refresh_snapshot(key, cancellation)?;
            let standing = refresh.merging.ok_or_else(unsaid)?;
            if standing.held == Some(Held::Settling) && left > 0 && !cancellation.is_cancelled() {
                thread::sleep(SETTLE);
                continue;
            }
            let pull_request = refresh.metadata.ok_or_else(unsaid)?;
            return Ok((
                pull_request,
                refresh.context.pull_request_id,
                standing,
                reading.finish(),
            ));
        }
        Err(unsaid())
    }

    /// The message GitHub would give the commit of a merge by `method`.
    fn proposed_message(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        method: MergeMethod,
        cancellation: &CancellationToken,
    ) -> Result<MergeMessage, GitHubError> {
        validate_node_id("pull_request_id", pull_request_id)?;
        let data = self.graphql(
            repository,
            "query($pullRequest:ID!,$method:PullRequestMergeMethod!){node(id:$pullRequest){... on PullRequest{mergeHeadline:viewerMergeHeadlineText(mergeType:$method) mergeBody:viewerMergeBodyText(mergeType:$method)}}}",
            vec![
                ("pullRequest", pull_request_id.into()),
                ("method", method.to_github().into()),
            ],
            cancellation,
        )?;
        let text = |pointer: &str| {
            data.pointer(pointer)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        match (text("/node/mergeHeadline"), text("/node/mergeBody")) {
            (Some(title), Some(body)) => Ok(MergeMessage { title, body }),
            _ => Err(GitHubError::Inspection(
                "GitHub didn't say what the commit would say".into(),
            )),
        }
    }

    /// Merges what the person confirmed, if it still is what they were shown,
    /// once and not after `send_by`.
    fn merge_confirmed(
        &self,
        confirmed: &Confirmed,
        send_by: Instant,
        cancellation: &CancellationToken,
    ) -> Result<Reply, GitHubError> {
        let key = &confirmed.pull_request;
        let (mut pull_request, id, standing, _) = self.settled(key, cancellation)?;
        if let Some(changed) = confirmed.changed(&standing) {
            return Ok(Reply::Failed(changed));
        }
        validate_node_id("pull_request_id", &id)?;
        validate_review_oid(&confirmed.head)?;
        let mut variables = vec![
            ("pullRequest", id.as_str().into()),
            ("head", confirmed.head.as_str().into()),
            ("method", confirmed.method.to_github().into()),
        ];
        // One that isn't sent leaves its field out of the input.
        if let Some(message) = &confirmed.message {
            variables.push(("headline", message.title.as_str().into()));
            variables.push(("body", message.body.as_str().into()));
        }
        let outcome = self.mutate_within(
            &key.repository,
            "mutation($pullRequest:ID!,$head:GitObjectID!,$method:PullRequestMergeMethod!,$headline:String,$body:String){mergePullRequest(input:{pullRequestId:$pullRequest,expectedHeadOid:$head,mergeMethod:$method,commitHeadline:$headline,commitBody:$body}){pullRequest{id state updatedAt mergedAt}}}",
            variables,
            "/mergePullRequest/pullRequest",
            Some((send_by, MERGE_WITHIN)),
            cancellation,
        )?;
        let merged = match outcome {
            ReviewMutationOutcome::Applied(merged) => merged,
            ReviewMutationOutcome::NotApplied { failure } => {
                return Ok(Reply::Failed(sentence(&failure.reported_detail())));
            }
            ReviewMutationOutcome::OutcomeUnknown { failure } => {
                return Ok(Reply::Unknown(format!(
                    "{} It may have merged all the same: look on GitHub before you try again.",
                    sentence(&failure.reported_detail())
                )));
            }
        };
        let text = |name: &str| merged[name].as_str().map(str::to_owned);
        pull_request.state = RemoteValue("MERGED".into());
        pull_request.merge_state_status = None;
        pull_request.merged_at = text("mergedAt");
        if let Some(updated_at) = text("updatedAt") {
            pull_request.updated_at = updated_at;
        }
        let reading = Reading::start();
        // Its merge is news of now, not of when it was asked for: a read made
        // meanwhile may still have found it open.
        record_discovered_pull_requests(
            &key.repository,
            [&pull_request],
            polling::now(),
            cancellation,
        );
        Ok(Reply::Merged {
            pull_request: Box::new(pull_request),
            read: reading.finish(),
        })
    }
}

impl Confirmed {
    /// What about the pull request, now at `standing`, is not what the person
    /// confirmed.
    fn changed(&self, standing: &Standing) -> Option<String> {
        if let Some(held) = &standing.held {
            return Some(held.reason(&standing.base));
        }
        if standing.head != self.head {
            return Some(
                "It wasn't merged, since it has other commits than you were shown. Read them first."
                    .into(),
            );
        }
        if standing.base != self.base {
            return Some(format!(
                "It wasn't merged, since it now goes into {} rather than {}.",
                standing.base, self.base
            ));
        }
        if !standing.methods.contains(&self.method) {
            return Some(format!(
                "It wasn't merged, since the repository doesn't allow \"{}\".",
                self.method.verb()
            ));
        }
        let unseen = unseen(&standing.against, &self.despite);
        if !unseen.is_empty() {
            return Some(format!(
                "It wasn't merged, since this is new: {}.",
                said(&unseen).join("; ")
            ));
        }
        match &self.message {
            Some(message) if message.title.trim().is_empty() => {
                Some("Give the commit a title to merge it.".into())
            }
            None if self.method.makes_a_commit() => {
                Some("Give the commit a title to merge it.".into())
            }
            _ => None,
        }
    }
}

/// `text` ended as a sentence, without the name of the program it came
/// through, which says nothing to the person.
fn sentence(text: &str) -> String {
    let text = text.trim();
    let text = text.strip_prefix("gh: ").unwrap_or(text);
    if text.ends_with(['.', '!', '?']) {
        text.to_owned()
    } else {
        format!("{text}.")
    }
}
