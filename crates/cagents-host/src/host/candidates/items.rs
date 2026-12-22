//! Requests about items of the Work board; see [`crate::candidates::items`].

use std::{collections::BTreeMap, path::Path};

use crate::{
    agent_execution::Authority,
    candidates::items::{
        Comment, ItemRecord, ItemRef, ItemRequest, Look, MAX_ITEMS, MAX_QUOTE_BYTES, Place,
    },
    github_identity::PullRequestKey,
    host::{client, control_gate, state::SharedHost},
    repository::Oid,
    terminal_ipc::ProtocolError,
    work::ItemKey,
};

use super::{
    Handle, actor, invalid,
    item_store::{Subject, Tie},
    permission_denied, repository_file,
    store::encode,
    validate_text,
};

const NOT_THE_PERSON: &str = "Only the person can leave or change these comments. \
     Comment on a filed candidate with `cagents candidates comment`.";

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
            } => {
                let comment = new_comment(id, text, place).map_err(invalid)?;
                self.change_item(host, &authority, &item, |store, item| {
                    store.keep_comment(item, &comment)
                })
            }
            ItemRequest::Reword {
                item,
                id,
                revision,
                text,
            } => {
                check_words(&text).map_err(invalid)?;
                self.change_item(host, &authority, &item, |store, item| {
                    store.reword_comment(item, id, revision, &text)
                })
            }
            ItemRequest::Remove { item, id, revision } => {
                self.change_item(host, &authority, &item, |store, item| {
                    store.remove_comment(item, id, revision, now_ms())
                })
            }
            ItemRequest::Give { comments, session } => {
                let _admitted = admit_person(host, &authority)?;
                self.store()
                    .give_comments(&comments, session, now_ms())
                    .map_err(invalid)?;
                Ok(Vec::new())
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
                self.change_item(host, &authority, &item, |store, item| {
                    store.keep_look(item, &look)
                })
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

    /// Makes a change that is only the person's to make.
    fn change_item(
        &self,
        host: &SharedHost,
        authority: &Authority,
        item: &ItemRef,
        change: impl FnOnce(&mut super::store::Store, &Subject) -> Result<ItemRecord, String>,
    ) -> Result<Vec<ItemRecord>, ProtocolError> {
        let subject = subject(item).map_err(invalid)?;
        let _admitted = admit_person(host, authority)?;
        let record = change(&mut self.store(), &subject).map_err(invalid)?;
        // The board may have moved on from what the person was shown.
        if let Some(work) = host.services().work() {
            work.tie_items(&item.project);
        }
        Ok(vec![record])
    }

    /// Files what is kept in `project` for a worktree or a branch under the
    /// branch and the pull request that work has come to be in, which `names`
    /// says. Done whenever the board learns more, before the worktree is used
    /// for another branch, or the branch's name for other work.
    pub(in crate::host) fn tie_items(
        &self,
        host: &SharedHost,
        project: &Path,
        names: impl FnOnce() -> Option<Names>,
    ) -> Result<(), String> {
        let Some(project) = project.to_str().filter(|project| !project.is_empty()) else {
            return Ok(());
        };
        let _notify = self.notify_guard(host);
        let loose = self.store().loose(project)?;
        if loose.is_empty() {
            return Ok(());
        }
        let Some(names) = names() else {
            return Ok(());
        };
        let ties: Vec<_> = loose
            .into_iter()
            .filter_map(|loose| {
                let branch = names.branches.get(&loose.key).cloned();
                let pull_request = (!loose.has_pull_request)
                    .then(|| {
                        let key = branch.as_ref().unwrap_or(&loose.key);
                        let mut opened = names.pull_requests.get(key)?.iter();
                        opened.find(|opened| opened.until_unix_ms > loose.at_unix_ms)
                    })
                    .flatten()
                    .map(|pull_request| pull_request.canonical.clone());
                (branch.is_some() || pull_request.is_some()).then_some(Tie {
                    loose,
                    branch,
                    pull_request,
                })
            })
            .collect();
        if ties.is_empty() {
            return Ok(());
        }
        self.store().tie(project, &ties)
    }
}

/// What the board knows the work in a project by, each by its storage key.
#[derive(Debug, Default)]
pub(in crate::host) struct Names {
    /// The branch each worktree is on.
    pub(in crate::host) branches: BTreeMap<String, String>,
    /// Each branch's pull requests, the first opened first. What was left on
    /// the branch belongs to the first that was still open after that: one
    /// finished before is about other work, as is one opened later still.
    pub(in crate::host) pull_requests: BTreeMap<String, Vec<Opened>>,
}

#[derive(Debug)]
pub(in crate::host) struct Opened {
    /// See [`PullRequestKey::canonical`].
    pub(in crate::host) canonical: String,
    /// When it merged or closed, or was last known to be open.
    pub(in crate::host) until_unix_ms: u64,
}

/// Admits a change that is only the person's to make, unless the daemon is
/// about to exit.
fn admit_person<'a>(
    host: &'a SharedHost,
    authority: &Authority,
) -> Result<control_gate::Shared<'a>, ProtocolError> {
    let admitted = client::control_gate(host)
        .shared_or_exit()
        .ok_or_else(ProtocolError::daemon_shutdown_committed)?;
    client::ensure_control_open(host)?;
    actor(host, authority)?
        .require_user()
        .map_err(|_| permission_denied(NOT_THE_PERSON))?;
    Ok(admitted)
}

fn subject(item: &ItemRef) -> Result<Subject, String> {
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
    let before_its_branch = match (&item.key, &item.worktree) {
        (ItemKey::Branch(_), Some(worktree)) => {
            let key = ItemKey::Worktree(worktree.clone());
            let stored = key.storage_key();
            // Nothing can have been kept under a name that is refused above.
            (stored.len() <= MAX_NAME_BYTES
                && ItemKey::from_storage_key(&stored).as_ref() == Some(&key))
            .then_some(stored)
        }
        _ => None,
    };
    Ok(Subject {
        project,
        key,
        before_its_branch,
        pull_request,
    })
}

fn new_comment(id: uuid::Uuid, text: String, place: Option<Place>) -> Result<Comment, String> {
    if id.is_nil() {
        return Err("Use a nonempty comment ID".into());
    }
    check_words(&text)?;
    Ok(Comment {
        id,
        at_unix_ms: now_ms(),
        text,
        revision: 0,
        place: place.map(check_place).transpose()?,
        earlier_pull_request: None,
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

fn now_ms() -> u64 {
    crate::chat::now_ms().unwrap_or_default()
}

#[cfg(test)]
mod tests;
