//! Merging a pull request from the phone ([`api::Feature::Merge`]).
//!
//! The daemon asks GitHub, judges and merges, by the same rules as for the
//! desktop's window: see [`cagents::github::merging`]. Here its question is
//! put in words for the phone, and what the phone confirms is sent on only as
//! the question had it. The offer's `seen` is what the person was shown, whole
//! rather than a digest of it, so that the daemon itself can tell what is new:
//! a check that finished well meanwhile stops nothing, and one that failed
//! does.

use cagents_mobile_api as api;
use serde::{Deserialize, Serialize};

use cagents::{
    control::{ControlClient, ControlError},
    github::merging::{self, Against, Asked, Confirmed, Held, MergeMessage, MergeMethod, Question},
    github_identity::PullRequestKey,
    work::Board,
};

use super::{
    bad_request,
    board::{self, unavailable},
    work,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    Ask {
        item: String,
        shown: Option<String>,
    },
    Merge {
        item: String,
        seen: String,
        message: Option<api::MergeWords>,
        anyway: bool,
    },
}

/// What an offer to merge says will be done, and despite what.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Seen {
    pull_request: PullRequestKey,
    head: String,
    base: String,
    method: MergeMethod,
    despite: Vec<Against>,
}

impl Request {
    /// The question or merge `call` asks for; `None` for a call that is
    /// neither.
    pub fn of(call: api::Call) -> Option<Self> {
        Some(match call {
            api::Call::AskMerge { item, shown } => Self::Ask { item, shown },
            api::Call::MergePullRequest {
                item,
                seen,
                message,
                anyway,
            } => Self::Merge {
                item,
                seen,
                message,
                anyway,
            },
            _ => return None,
        })
    }

    pub fn merges(&self) -> bool {
        matches!(self, Self::Merge { .. })
    }

    fn item(&self) -> &str {
        match self {
            Self::Ask { item, .. } | Self::Merge { item, .. } => item,
        }
    }

    pub fn run(self, control: &mut ControlClient) -> Result<api::Reply, api::Error> {
        let board = board::read(control)?;
        self.answer(&board, |request| control.merge_pull_request(request))
    }

    /// Answers for an item of `board`, by what the daemon says to `ask`.
    fn answer(
        self,
        board: &Board,
        ask: impl FnOnce(merging::Request) -> Result<Option<merging::Reply>, ControlError>,
    ) -> Result<api::Reply, api::Error> {
        let pull_request = board::pull_request_of(board, self.item())?;
        match self {
            Self::Ask { shown, .. } => {
                let asked = Asked {
                    pull_request: pull_request.clone(),
                    shown,
                };
                let reply = ask(merging::Request::Ask(asked)).map_err(work::not_done)?;
                match reply.ok_or_else(too_old)? {
                    merging::Reply::Question(question) => Ok(api::Reply {
                        merge: Some(Box::new(offer(pull_request, *question)?)),
                        ..Default::default()
                    }),
                    merging::Reply::Failed(reason) | merging::Reply::Unknown(reason) => {
                        Err(unavailable(&reason))
                    }
                    merging::Reply::Merged { .. } => Err(unavailable(
                        "The computer's cagents background service answered something else.",
                    )),
                }
            }
            Self::Merge {
                seen,
                message,
                anyway,
                ..
            } => {
                let confirmed = confirmed(pull_request, &seen, message, anyway)?;
                let reply = match ask(merging::Request::Merge(Box::new(confirmed))) {
                    Ok(reply) => reply.ok_or_else(too_old)?,
                    Err(
                        error @ (ControlError::NotSent(_)
                        | ControlError::Remote { .. }
                        | ControlError::DeviceAccess(_)),
                    ) => return Err(work::not_done(error)),
                    Err(error) => return Err(unsure(&error.to_string())),
                };
                match reply {
                    merging::Reply::Merged { pull_request, .. } => Ok(api::Reply {
                        done: Some(Box::new(api::WorkDone {
                            text: format!(
                                "Merged #{} into {}.",
                                pull_request.number, pull_request.base_ref_name
                            ),
                            url: None,
                        })),
                        ..Default::default()
                    }),
                    merging::Reply::Failed(reason) => Err(unavailable(&reason)),
                    merging::Reply::Unknown(reason) => {
                        Err(work::error(api::ErrorCode::OutcomeUnknown, &reason))
                    }
                    merging::Reply::Question(_) => Err(unsure("its answer didn't say")),
                }
            }
        }
    }
}

/// `question` as the phone shows it.
fn offer(pull_request: PullRequestKey, question: Question) -> Result<api::MergeOffer, api::Error> {
    let Question {
        pull_request: found,
        standing,
        message,
        left_out,
        ..
    } = question;
    let method = standing.methods.first().copied();
    let mut offer = api::MergeOffer {
        seen: None,
        number: pull_request.number,
        title: found.title,
        repository: format!(
            "{}/{}",
            pull_request.repository.owner, pull_request.repository.name
        ),
        head: found.head_ref_name,
        base: standing.base.clone(),
        commit: standing.head.clone(),
        verb: method.map_or("Merge", MergeMethod::verb).into(),
        message: message.map(|message| api::MergeWords {
            title: message.title,
            body: message.body,
        }),
        left_out,
        against: merging::said(&standing.against),
        held: standing
            .held
            .as_ref()
            .map(|held| held.reason(&standing.base)),
        again: matches!(
            standing.held,
            Some(Held::Settling | Held::ReviewsUnread | Held::ChecksUnread)
        ),
        merged: standing.held == Some(Held::Merged),
    };
    if standing.held.is_none() {
        let seen = Seen {
            pull_request,
            head: standing.head,
            base: standing.base,
            method: method.ok_or_else(|| {
                unavailable("GitHub's answer names no way of merging this pull request.")
            })?,
            despite: standing.against,
        };
        offer.seen = Some(
            serde_json::to_string(&seen)
                .map_err(|error| unavailable(&format!("Couldn't offer to merge it: {error}")))?,
        );
    }
    Ok(offer)
}

/// The merge the person confirmed of `pull_request`, the item's own.
fn confirmed(
    pull_request: PullRequestKey,
    seen: &str,
    message: Option<api::MergeWords>,
    anyway: bool,
) -> Result<Confirmed, api::Error> {
    let seen: Seen = serde_json::from_str(seen)
        .map_err(|_| bad_request("Nothing was merged: look at the pull request again first."))?;
    if seen.pull_request != pull_request {
        return Err(bad_request(
            "Nothing was merged: this work has another pull request now. Look again first.",
        ));
    }
    if !seen.despite.is_empty() && !anyway {
        return Err(bad_request(
            "Nothing was merged: something stands against it. Choose to merge anyway first.",
        ));
    }
    let message = match (seen.method.makes_a_commit(), message) {
        (true, Some(message)) if !message.title.trim().is_empty() => Some(MergeMessage {
            title: message.title.trim().to_owned(),
            body: message.body.trim_end().to_owned(),
        }),
        (true, _) => {
            return Err(bad_request(
                "Nothing was merged: the commit it makes needs a title.",
            ));
        }
        (false, None) => None,
        (false, Some(_)) => {
            return Err(bad_request(
                "Nothing was merged: its commits go in as they are, without a message.",
            ));
        }
    };
    Ok(Confirmed {
        pull_request,
        head: seen.head,
        base: seen.base,
        method: seen.method,
        message,
        despite: seen.despite,
    })
}

fn too_old() -> api::Error {
    unavailable(&cagents::device_service::older_service_on_phone(
        "The cagents running in the background on the computer is too old to merge pull requests.",
    ))
}

/// It may or may not have been merged.
fn unsure(why: &str) -> api::Error {
    work::error(
        api::ErrorCode::OutcomeUnknown,
        &format!("The computer's answer was lost, so it may have merged all the same: {why}"),
    )
}

#[cfg(test)]
#[path = "merge_tests.rs"]
mod tests;
