//! The steward queue: branches and pull requests the person, or an agent with
//! Full approvals, marked for an agent to work through, softly or up to
//! merging them. The queue only keeps them in order. What runs is an
//! automation of the person's own, started by
//! [`When::StewardQueue`](crate::automations::When::StewardQueue) once for
//! each item, in that item's worktree, with a prompt they wrote.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::items::ItemRef;
use crate::{
    github_identity::PullRequestKey,
    model::{AgentId, TerminalId},
    prompt_data::{self, Prompt},
    work::{ItemKey, branch_display, branch_name},
};

/// How many items one request can name.
pub const MAX_ITEMS: usize = super::items::MAX_ITEMS;

/// How many runs of one automation may work on the queue at once.
pub const MAX_AT_ONCE: u32 = 8;

/// How far an item is to be taken.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Left for the person to merge.
    #[default]
    Soft,
    /// Up to merging it.
    Merge,
}

impl Mode {
    /// As `{mode}` in a prompt and the command line say it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Soft => "soft",
            Self::Merge => "merge",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Soft => "Steward",
            Self::Merge => "Steward and merge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Waits for its turn.
    Queued,
    /// An automation's run works on it.
    Running,
    /// Its run asks something, or ended without saying how.
    NeedsMe,
    Done,
    Failed,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Running => "Running",
            Self::NeedsMe => "Needs you",
            Self::Done => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// The automation that took an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Taker {
    pub id: Uuid,
    pub name: String,
}

/// One marked item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: Uuid,
    pub item: ItemRef,
    pub mode: Mode,
    pub state: State,
    pub queued_at_unix_ms: u64,
    /// The session of the agent that queued it, or that said last how far it
    /// is to be taken. Absent where the person did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_by: Option<TerminalId>,
    /// When its run ended, after which the item no longer changes by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_unix_ms: Option<u64>,
    /// Whose run it has or had. For one that still waits, the automation that
    /// would take it now, and `None` while none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub automation: Option<Taker>,
    /// The run in that automation's history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firing: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    /// Why it is in this state, where that needs saying.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Entry {
    /// Whether a run has it now, so it can't be changed or taken off.
    pub fn is_held(&self) -> bool {
        self.firing.is_some() && self.finished_at_unix_ms.is_none()
    }

    pub fn is(&self, item: &ItemRef) -> bool {
        same_work(&self.item, item)
    }
}

/// Whether two names are of the same work: the same pull request where both
/// have one, and otherwise the same branch or worktree of a project.
pub fn same_work(a: &ItemRef, b: &ItemRef) -> bool {
    match (&a.pull_request, &b.pull_request) {
        (Some(a), Some(b)) => same_pull_request(a, b),
        _ => a.project == b.project && a.key == b.key,
    }
}

/// Whether two addresses are of one pull request.
pub fn same_pull_request(a: &str, b: &str) -> bool {
    a == b
        || match (PullRequestKey::from_url(a), PullRequestKey::from_url(b)) {
            (Ok(a), Ok(b)) => a.canonical() == b.canonical(),
            _ => false,
        }
}

/// A request of `steward.queue.v1`, answered with the whole queue. Any
/// session can read it; the person and agents with Full approvals change it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Request {
    Read,
    /// Puts items at the end of the queue, in this order. One that already
    /// waits keeps its place and takes this mode; one that a run has stays as
    /// it is; one that is finished is queued again.
    Mark {
        items: Vec<ItemRef>,
        mode: Mode,
    },
    /// Moves an item that waits in front of another, or to the end.
    Move {
        id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<Uuid>,
    },
    /// Takes items off the queue. Those that a run has stay until it is
    /// stopped; that is refused where there are no others.
    Remove {
        ids: Vec<Uuid>,
    },
}

/// The queue: first what runs, then what waits in the order it will be taken,
/// then what is finished, newest first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queue {
    pub entries: Vec<Entry>,
}

impl Queue {
    pub fn of(&self, item: &ItemRef) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.is(item))
    }
}

/// What a run is about, as its automation's prompt can name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Work {
    pub project: PathBuf,
    /// The project's main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    /// The checkout the run works in; `None` for a branch without one. Its run
    /// starts in the automation's own folder, or for work of another project,
    /// in that one's main checkout.
    pub worktree: Option<PathBuf>,
    pub branch: Option<String>,
    /// Its address.
    pub pull_request: Option<String>,
    pub mode: Mode,
}

/// What an automation's prompt can hold for each item, and what stands there
/// in its run.
pub const PLACEHOLDERS: [(&str, &str); 4] = [
    ("{worktree}", "the folder of its worktree"),
    ("{branch}", "its branch"),
    ("{pull_request}", "the address of its pull request"),
    ("{mode}", "“soft” or “merge”"),
];

impl Work {
    /// The folder its run works in, for an automation of `own` project that
    /// works in `directory`.
    pub fn folder<'a>(&'a self, own: &Path, directory: &'a Path) -> &'a Path {
        match (&self.worktree, &self.root) {
            (Some(worktree), _) => worktree,
            (None, _) if self.project == own => directory,
            (None, Some(root)) => root,
            (None, None) => &self.project,
        }
    }

    /// `prompt` with its placeholders filled in, and nothing else in it
    /// changed. One the item has nothing for reads “none”. The folder and the
    /// branch, whose names can be anyone's, are named there and follow as
    /// data, as is an address that isn't plainly a pull request's.
    pub fn prompt(&self, prompt: &str) -> String {
        let path = |path: &Path| path.to_string_lossy().into_owned();
        let address = self
            .pull_request
            .as_deref()
            .and_then(prompt_data::pull_request_address);
        // In the order of `PLACEHOLDERS`: what stands there, and otherwise
        // the value it names.
        let values = [
            (None, "worktree", self.worktree.as_deref().map(path)),
            (None, "branch", self.branch.clone()),
            (address, "pull_request", self.pull_request.clone()),
            (Some(self.mode.word().to_owned()), "mode", None),
        ];
        let mut named = [false; PLACEHOLDERS.len()];
        let mut filled = String::with_capacity(prompt.len());
        let mut rest = prompt;
        while let Some(at) = rest.find('{') {
            filled.push_str(&rest[..at]);
            rest = &rest[at..];
            match PLACEHOLDERS
                .iter()
                .position(|(placeholder, _)| rest.starts_with(placeholder))
            {
                Some(index) => {
                    match &values[index] {
                        (Some(said), ..) => filled.push_str(said),
                        (None, name, Some(_)) => {
                            named[index] = true;
                            filled.push_str(&prompt_data::named(name));
                        }
                        (None, _, None) => filled.push_str("none"),
                    }
                    rest = &rest[PLACEHOLDERS[index].0.len()..];
                }
                None => {
                    filled.push('{');
                    rest = &rest[1..];
                }
            }
        }
        filled.push_str(rest);
        let mut prompt = Prompt::new(filled);
        if named.contains(&true) {
            prompt.explain_names();
            prompt.data(
                values
                    .into_iter()
                    .zip(named)
                    .filter(|(_, named)| *named)
                    .filter_map(|((_, name, value), _)| Some((name, value?.into()))),
            );
        }
        prompt.finish()
    }

    /// The item in a few words, for a run's history.
    pub fn label(&self) -> String {
        self.branch
            .clone()
            .or_else(|| {
                let folder = self.worktree.as_ref()?.file_name()?;
                Some(folder.to_string_lossy().into_owned())
            })
            .or_else(|| self.pull_request.clone())
            .unwrap_or_default()
    }
}

/// How an item is called where only its name is at hand.
pub fn name(item: &ItemRef) -> String {
    match &item.key {
        ItemKey::Branch(identity) => branch_display(&branch_name(identity)),
        ItemKey::Worktree(path) => path.file_name().map_or_else(
            || path.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt_data::{HOSTILE, split};

    fn work() -> Work {
        Work {
            project: "/app/.git".into(),
            root: Some("/app".into()),
            worktree: Some("/app/.worktrees/fix".into()),
            branch: Some("{mode}".into()),
            pull_request: None,
            mode: Mode::Merge,
        }
    }

    #[test]
    fn a_prompt_is_the_persons_own_with_its_placeholders_filled_in_once() {
        let asked = "Review {branch} in {worktree} ({pull_request}); {mode}. {other} {";
        let (words, values) = split(&work().prompt(asked));
        assert!(
            words.starts_with("Review <branch> in <worktree> (none); merge. {other} {\n\n"),
            "{words}"
        );
        assert_eq!(
            values,
            [serde_json::json!({"worktree": "/app/.worktrees/fix", "branch": "{mode}"})]
        );
        // Nothing follows a prompt that names nothing of the item.
        assert_eq!(work().prompt("Tidy up"), "Tidy up");
        let opened = Work {
            pull_request: Some("https://github.com/Me/App/pull/7".into()),
            ..work()
        };
        assert_eq!(
            opened.prompt("Take {pull_request} on: {mode}"),
            "Take https://github.com/Me/App/pull/7 on: merge"
        );
    }

    #[test]
    fn nothing_an_item_is_called_changes_what_its_run_is_told_to_do() {
        let asked = "Review {branch} in {worktree} ({pull_request}); {mode}.";
        let told = |name: &str| {
            let work = Work {
                worktree: Some(name.into()),
                branch: Some(name.into()),
                pull_request: Some(name.into()),
                ..work()
            };
            split(&work.prompt(asked))
        };
        let (words, _) = told("fix");
        for hostile in HOSTILE {
            let (hostile_words, values) = told(hostile);
            assert_eq!(hostile_words, words, "{hostile:?}");
            for name in ["worktree", "branch", "pull_request"] {
                assert_eq!(values[0][name], **hostile, "{name}");
            }
        }
        // With its pull request known by number, only the names are data.
        let known = |branch: &str| {
            let work = Work {
                branch: Some(branch.into()),
                pull_request: Some("https://github.com/Me/App/pull/7".into()),
                ..work()
            };
            split(&work.prompt(asked))
        };
        let (words, _) = known("fix");
        assert!(words.contains("(https://github.com/Me/App/pull/7); merge."));
        for hostile in HOSTILE {
            let (told, values) = known(hostile);
            assert_eq!(told, words, "{hostile:?}");
            assert_eq!(values[0].get("pull_request"), None);
        }
    }

    #[test]
    fn a_run_works_in_the_items_worktree_or_else_in_its_projects_folder() {
        let folder = |work: &Work, own: &str| {
            work.folder(Path::new(own), Path::new("/automation"))
                .to_path_buf()
        };
        let mut work = work();
        assert_eq!(
            folder(&work, "/other/.git"),
            Path::new("/app/.worktrees/fix")
        );
        work.worktree = None;
        assert_eq!(folder(&work, "/app/.git"), Path::new("/automation"));
        assert_eq!(folder(&work, "/other/.git"), Path::new("/app"));
    }

    #[test]
    fn work_is_known_by_its_pull_request_and_otherwise_by_its_branch() {
        let branch = |project: &str, name: &str, pull_request: Option<&str>| ItemRef {
            project: project.into(),
            key: ItemKey::Branch(name.into()),
            pull_request: pull_request.map(Into::into),
        };
        let one = "https://github.com/Me/App/pull/7";
        assert!(same_work(
            &branch("/app", "fix", Some(one)),
            &branch("", "other", Some("https://github.com/me/app/pull/7")),
        ));
        // Marked before its pull request was opened.
        assert!(same_work(
            &branch("/app", "fix", None),
            &branch("/app", "fix", Some(one)),
        ));
        assert!(!same_work(
            &branch("/app", "fix", Some("https://github.com/me/app/pull/8")),
            &branch("/app", "fix", Some(one)),
        ));
        assert!(!same_work(
            &branch("/app", "fix", None),
            &branch("/lib", "fix", None),
        ));
    }
}
