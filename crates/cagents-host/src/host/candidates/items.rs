//! Requests about items of the Work board; see [`crate::candidates::items`].

use crate::{
    agent_execution::Authority,
    candidates::{
        MAX_LIMIT,
        items::{Comment, ItemRecord, ItemRef, ItemRequest, Look, MAX_QUOTE_BYTES, Place},
    },
    github_identity::PullRequestKey,
    host::state::SharedHost,
    repository::Oid,
    terminal_ipc::ProtocolError,
    work::ItemKey,
};

use super::{
    Handle, admit_person, invalid, item_store::Subject, repository_file, store::encode,
    validate_text,
};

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
                was,
                text,
            } => {
                validate_text(&text, true).map_err(invalid)?;
                self.change_item(host, &authority, &item, |store, item| {
                    store.reword_comment(item, id, &was, &text)
                })
            }
            ItemRequest::Remove { item, id } => {
                self.change_item(host, &authority, &item, |store, item| {
                    store.remove_comment(item, id, now_ms())
                })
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
        if items.len() > usize::from(MAX_LIMIT) {
            return Err(format!("Read at most {MAX_LIMIT} candidates at once"));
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
        Ok(vec![record])
    }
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
    let place = if !project.is_empty() {
        if !item.project.is_absolute() {
            return Err("Name the candidate's project by its path".into());
        }
        Some((project.to_owned(), key))
    } else if pull_request.is_some() {
        None
    } else {
        return Err("Name the candidate's project or its pull request".into());
    };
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
        place,
        before_its_branch,
        pull_request,
    })
}

/// The pull requests known to have merged in the items' projects.
pub(super) fn merged(host: &SharedHost, items: &[ItemRef]) -> HashSet<String> {
    let projects: BTreeSet<&Path> = items.iter().map(|item| item.project.as_path()).collect();
    host.services().work().map_or_else(HashSet::new, |work| {
        work.merged_pull_requests(&projects)
            .iter()
            .map(PullRequestKey::canonical)
            .collect()
    })
}

fn new_comment(id: uuid::Uuid, text: String, place: Option<Place>) -> Result<Comment, String> {
    if id.is_nil() {
        return Err("Use a nonempty comment ID".into());
    }
    validate_text(&text, true)?;
    Ok(Comment {
        id,
        at_unix_ms: now_ms(),
        text,
        place: place.map(check_place).transpose()?,
        given: None,
        earlier_pull_request: None,
    })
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
