//! Requests about items of the Work board; see [`crate::candidates::items`].

use std::{collections::BTreeMap, path::Path};

use crate::{
    agent_execution::Authority,
    candidates::items::{
        Comment, ItemRecord, ItemRef, ItemRequest, Look, MAX_ITEMS, MAX_QUOTE_BYTES, Place,
    },
    github_identity::PullRequestKey,
    host::{agent_execution::terminals::Act, client, control_gate, state::SharedHost},
    repository::Oid,
    terminal_ipc::ProtocolError,
    work::ItemKey,
};

use super::{
    Actor, Handle, Reviewer, actor, invalid, item_store::Subject, permission_denied,
    repository_file, store::encode, validate_text,
};

const NOT_A_REVIEWER: &str = "Only the person and agents with Full approvals can leave or change these comments. \
     Comment on a candidate you work on with `cagents candidates comment`.";

/// The longest project path or key a request can name.
const MAX_NAME_BYTES: usize = 4096;

/// The most the records of one reply may take, within a frame. A single
/// item's always fit.
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

impl Handle {
    /// Answers with the record of each item the request names.
    pub(in crate::host) fn process_items(
        &self,
        host: &SharedHost,
        authority: Authority,
        request: ItemRequest,
    ) -> Result<Vec<ItemRecord>, ProtocolError> {
        let _notify = self.notify_guard(host);
        match request {
            ItemRequest::Read { items } => self.read_items(&items).map_err(invalid),
            ItemRequest::Waiting { after } => {
                let after = after.as_ref().map(subject).transpose().map_err(invalid)?;
                self.store()
                    .waiting_items(after.as_ref(), MAX_ITEMS, MAX_REPLY_BYTES)
                    .map_err(invalid)
            }
            ItemRequest::Comment {
                item,
                id,
                text,
                place,
                head,
            } => {
                let comment = new_comment(id, text, place, head).map_err(invalid)?;
                let subject = subject(&item).map_err(invalid)?;
                let (_admitted, by) = admit_reviewer(host, &authority, NOT_A_REVIEWER)?;
                let by = by.map(|agent| agent.session);
                let record = self
                    .store()
                    .keep_comment(&subject, &Comment { by, ..comment })
                    .map_err(invalid)?;
                Ok(vec![record])
            }
            ItemRequest::Reword {
                item,
                id,
                revision,
                text,
            } => {
                check_words(&text).map_err(invalid)?;
                let subject = subject(&item).map_err(invalid)?;
                let (_admitted, by) = admit_reviewer(host, &authority, NOT_A_REVIEWER)?;
                let session = by.map(|agent| agent.session);
                let mut store = self.store();
                // The words of whoever wrote it are gone once it is reworded.
                let own = store.item_record(&subject).is_ok_and(|record| {
                    let mut comments = record.comments.iter();
                    comments.any(|comment| comment.id == id && comment.by == session)
                });
                let act = (!own).then(|| act(by, "reword_comment", [id]));
                let result = store
                    .reword_comment(&subject, id, revision, &text, session)
                    .map_err(invalid);
                if let Some(act) = act {
                    act.end_with(&result);
                }
                Ok(vec![result?])
            }
            ItemRequest::Remove { item, id, revision } => {
                let subject = subject(&item).map_err(invalid)?;
                let (_admitted, by) = admit_reviewer(host, &authority, NOT_A_REVIEWER)?;
                let act = act(by, "remove_comment", [id]);
                let result = self
                    .store()
                    .remove_comment(&subject, id, revision, now_ms())
                    .map_err(invalid);
                act.end_with(&result);
                Ok(vec![result?])
            }
            ItemRequest::Give { comments, session } => {
                let (_admitted, by) = admit_reviewer(host, &authority, NOT_A_REVIEWER)?;
                let act = act(by, "give_comments", comments.iter().map(|given| given.id));
                let result = self
                    .store()
                    .give_comments(&comments, session, now_ms())
                    .map_err(invalid);
                act.end_with(&result);
                result.map(|()| Vec::new())
            }
            ItemRequest::Seen {
                item,
                head,
                at_unix_ms,
            } => {
                check_commit(head.as_deref()).map_err(invalid)?;
                let now = now_ms();
                let look = Look {
                    at_unix_ms: at_unix_ms.map_or(now, |at| at.min(now)),
                    head,
                };
                let subject = subject(&item).map_err(invalid)?;
                let (_admitted, actor) = admit(host, &authority)?;
                actor.require_user().map_err(permission_denied)?;
                let record = self.store().keep_look(&subject, &look).map_err(invalid)?;
                Ok(vec![record])
            }
        }
    }

    fn read_items(&self, items: &[ItemRef]) -> Result<Vec<ItemRecord>, String> {
        if items.len() > MAX_ITEMS {
            return Err(format!("Read at most {MAX_ITEMS} candidates at once"));
        }
        let subjects = items.iter().map(subject).collect::<Result<Vec<_>, _>>()?;
        let store = self.store();
        let mut size = 0;
        subjects
            .iter()
            .map(|item| {
                let record = store.item_record(item)?;
                size += encode(&record)?.len();
                if size > MAX_REPLY_BYTES {
                    return Err("Read fewer candidates at once".into());
                }
                Ok(record)
            })
            .collect()
    }

    /// Files the comments on branches in `project` that were in no pull
    /// request under the one each branch went into, which `opened` says. Done
    /// whenever GitHub answers, before the branch's name is used again for
    /// other work.
    pub(in crate::host) fn tie_items(
        &self,
        host: &SharedHost,
        project: &Path,
        opened: impl FnOnce() -> OpenedFrom,
    ) -> Result<(), String> {
        let Some(project) = project.to_str().filter(|project| !project.is_empty()) else {
            return Ok(());
        };
        let _notify = self.notify_guard(host);
        let loose = self.store().loose(project)?;
        if loose.is_empty() {
            return Ok(());
        }
        let opened = opened();
        let ties: Vec<_> = loose
            .into_iter()
            .filter_map(|loose| {
                let mut opened = opened.get(&loose.key)?.iter();
                let into = opened.find(|opened| opened.until_unix_ms > loose.at_unix_ms)?;
                Some((loose.sequence, into.canonical.clone()))
            })
            .collect();
        if ties.is_empty() {
            return Ok(());
        }
        self.store().tie(&ties)
    }
}

/// The pull requests from each branch, by its storage key, the first opened
/// first. What was left on the branch belongs to the first that was still
/// open after that: one finished before is about other work, as is one opened
/// later still.
pub(in crate::host) type OpenedFrom = BTreeMap<String, Vec<Opened>>;

#[derive(Debug)]
pub(in crate::host) struct Opened {
    /// See [`PullRequestKey::canonical`].
    pub(in crate::host) canonical: String,
    /// When it merged or closed, or was last known to be open.
    pub(in crate::host) until_unix_ms: u64,
}

/// Admits a change of the person or of an agent with Full approvals, who is
/// returned to be recorded, unless the daemon is about to exit.
pub(super) fn admit_reviewer<'a>(
    host: &'a SharedHost,
    authority: &Authority,
    refusal: &'static str,
) -> Result<(control_gate::Shared<'a>, Option<Reviewer>), ProtocolError> {
    let (admitted, actor) = admit(host, authority)?;
    actor
        .require_reviewer()
        .map_err(|_| permission_denied(refusal))?;
    Ok((admitted, actor.agent()))
}

/// What the daemon's log says that `by` did to the comments or queue items
/// `ids`, as no record of theirs says who did.
pub(super) fn act(
    by: Option<Reviewer>,
    request: &'static str,
    ids: impl IntoIterator<Item = uuid::Uuid>,
) -> Act {
    let ids: Vec<_> = ids.into_iter().map(|id| id.to_string()).collect();
    Act::by(by.map(|agent| agent.lineage), request, ids.join(" "))
}

fn admit<'a>(
    host: &'a SharedHost,
    authority: &Authority,
) -> Result<(control_gate::Shared<'a>, Actor), ProtocolError> {
    let admitted = host
        .control_gate()
        .shared_or_exit()
        .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
    client::ensure_control_open(host)?;
    let actor = actor(host, authority)?;
    Ok((admitted, actor))
}

pub(super) fn subject(item: &ItemRef) -> Result<Subject, String> {
    let key = item.key.storage_key();
    // Only a key that reads back as itself still names the item later.
    if key.len() > MAX_NAME_BYTES
        || key.contains('\0')
        || ItemKey::from_storage_key(&key).as_ref() != Some(&item.key)
    {
        return Err("Name the candidate by its branch or its worktree's path".into());
    }
    let pull_request = item
        .pull_request
        .as_deref()
        .map(PullRequestKey::from_url)
        .transpose()?
        .map(|pull_request| pull_request.canonical());
    let project = item
        .project
        .to_str()
        .filter(|project| project.len() <= MAX_NAME_BYTES && !project.contains('\0'))
        .ok_or("Name the candidate's project by its path")?;
    let project = (!project.is_empty()).then(|| project.to_owned());
    if project.is_some() && !item.project.is_absolute() {
        return Err("Name the candidate's project by its path".into());
    }
    if project.is_none() && pull_request.is_none() {
        return Err("Name the candidate's project or its pull request".into());
    }
    Ok(Subject {
        project,
        key,
        pull_request,
    })
}

fn new_comment(
    id: uuid::Uuid,
    text: String,
    place: Option<Place>,
    head: Option<String>,
) -> Result<Comment, String> {
    if id.is_nil() {
        return Err("Use a nonempty comment ID".into());
    }
    check_words(&text)?;
    check_commit(head.as_deref())?;
    Ok(Comment {
        id,
        at_unix_ms: now_ms(),
        text,
        revision: 0,
        place: place.map(check_place).transpose()?,
        head,
        by: None,
        pull_request: None,
        given: None,
    })
}

fn check_words(text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("Write something in the comment first".into());
    }
    validate_text(text, true)
}

fn check_place(mut place: Place) -> Result<Place, String> {
    match &mut place {
        Place::File {
            path,
            lines,
            commit,
        } => {
            repository_file(path).ok_or("Name the file by its path in the repository")?;
            check_commit(commit.as_deref())?;
            if let Some(lines) = lines {
                if lines.first == 0 || lines.last < lines.first {
                    return Err("Count lines from 1, the first before the last".into());
                }
                if let Some(quote) = &mut lines.quote {
                    cut_quote(quote);
                }
            }
        }
        Place::Picture {
            address,
            description,
            spot,
        } => {
            if address.trim().is_empty()
                || address.len() > MAX_NAME_BYTES
                || address.chars().any(char::is_control)
            {
                return Err("Name the picture by its address".into());
            }
            if spot.is_some_and(|spot| spot.across > 100 || spot.down > 100) {
                return Err("Give the spot in percent of the picture's size".into());
            }
            if let Some(description) = description {
                cut_quote(description);
            }
        }
        Place::Other => return Err("This version of cagents can't keep a comment there".into()),
    }
    Ok(place)
}

/// Leaves as much of `quote` as is kept, without what no prompt can hold.
fn cut_quote(quote: &mut String) {
    quote.retain(|character| character != '\0');
    quote.truncate(quote.floor_char_boundary(MAX_QUOTE_BYTES));
}

fn check_commit(commit: Option<&str>) -> Result<(), String> {
    match commit {
        Some(commit) if Oid::parse_object(commit).is_err() => {
            Err("Name the commit by its full ID".into())
        }
        _ => Ok(()),
    }
}

pub(super) fn now_ms() -> u64 {
    crate::chat::now_ms().unwrap_or_default()
}

#[cfg(test)]
mod tests;
