//! What a window keeps of the names and orders a person gave the shared
//! sidebar until the registry answers, so that they outlive the window.
//!
//! Each records what the registry showed before it. The window that opens next
//! reads the registry first: a change that arrived is done with, one the
//! registry still waits for is sent, and one that something else has replaced
//! since is dropped. Deletions are never kept.

use std::collections::HashSet;
use std::hash::Hash;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{NavigationItem, merge_navigation_fallback, reorder_navigation, reorder_projects};
use crate::model::ChannelId;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentSidebar {
    /// One for each channel.
    #[serde(default)]
    pub names: Vec<UnsentChannelName>,
    #[serde(default)]
    pub projects: Option<UnsentOrder<PathBuf>>,
    /// One for each project whose channels and worktrees were moved.
    #[serde(default)]
    pub contents: Vec<UnsentContents>,
}

impl UnsentSidebar {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.projects.is_none() && self.contents.is_empty()
    }
}

/// The name a person gave a channel, or an empty one for the name they removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentChannelName {
    pub registry: Uuid,
    pub channel: ChannelId,
    /// The person's names the registry can hold if nobody else named the
    /// channel since: the one it showed, and those given on the way to `name`.
    pub seen: Vec<String>,
    pub name: String,
}

/// What became of a kept name, as the registry's own shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptName {
    Arrived,
    Unsent,
    /// The channel was named otherwise since, or is gone.
    Replaced,
}

impl UnsentChannelName {
    /// `held` is the person's name the registry holds, if it has the channel.
    pub fn settle(&self, held: Option<&str>) -> KeptName {
        match held {
            Some(held) if held == self.name => KeptName::Arrived,
            Some(held) if self.seen.iter().any(|seen| seen == held) => KeptName::Unsent,
            _ => KeptName::Replaced,
        }
    }
}

/// Moves a person made in a list that started as `seen`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentOrder<T> {
    pub registry: Uuid,
    /// Empty if nobody had arranged it.
    pub seen: Vec<T>,
    pub moves: Vec<UnsentMove<T>>,
}

/// As [`ModelEdit::ReorderNavigation`](super::ModelEdit::ReorderNavigation)
/// and [`ModelEdit::ReorderProjects`](super::ModelEdit::ReorderProjects) say
/// it. Without a `source`, the list goes back to its automatic order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentMove<T> {
    pub source: Option<T>,
    pub before: Option<T>,
    pub fallback: Vec<T>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentContents {
    pub repository: PathBuf,
    pub order: UnsentOrder<NavigationItem>,
}

impl<T: Clone + Eq + Hash> UnsentOrder<T> {
    /// The moves the registry has yet to make, given the order it holds now.
    /// `None` when that is none this window left it in: someone else has
    /// arranged the list since.
    fn left(
        &self,
        held: &[T],
        apply: impl Fn(&mut Vec<T>, &UnsentMove<T>),
    ) -> Option<&[UnsentMove<T>]> {
        let mut order = self.seen.clone();
        let mut left = same_order(&order, held).then_some(&self.moves[..]);
        for (index, step) in self.moves.iter().enumerate() {
            apply(&mut order, step);
            if same_order(&order, held) {
                left = Some(&self.moves[index + 1..]);
            }
        }
        left
    }
}

impl UnsentOrder<PathBuf> {
    pub fn projects_left(&self, held: &[PathBuf]) -> Option<&[UnsentMove<PathBuf>]> {
        self.left(held, |order, step| match &step.source {
            Some(source) => {
                reorder_projects(order, source, step.before.as_deref(), &step.fallback);
            }
            None => order.clear(),
        })
    }
}

impl UnsentOrder<NavigationItem> {
    pub fn contents_left(&self, held: &[NavigationItem]) -> Option<&[UnsentMove<NavigationItem>]> {
        self.left(held, |order, step| match &step.source {
            Some(source) => {
                if order.is_empty() {
                    order.clone_from(&step.fallback);
                }
                merge_navigation_fallback(order, &step.fallback);
                reorder_navigation(order, source, step.before.as_ref());
            }
            None => order.clear(),
        })
    }
}

/// Whether what both lists hold is in the same order. What only one holds was
/// added or removed since, which is no arrangement; but an arranged list never
/// passes for one nobody arranged.
fn same_order<T: Eq + Hash>(one: &[T], other: &[T]) -> bool {
    if one.is_empty() != other.is_empty() {
        return false;
    }
    let in_one: HashSet<&T> = one.iter().collect();
    let in_other: HashSet<&T> = other.iter().collect();
    one.iter()
        .filter(|item| in_other.contains(item))
        .eq(other.iter().filter(|item| in_one.contains(item)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn step(source: &str, before: Option<&str>, fallback: &[&str]) -> UnsentMove<PathBuf> {
        UnsentMove {
            source: Some(source.into()),
            before: before.map(Into::into),
            fallback: paths(fallback),
        }
    }

    #[test]
    fn a_name_is_sent_only_over_one_this_window_saw() {
        let kept = UnsentChannelName {
            registry: Uuid::from_u128(1),
            channel: ChannelId::new(),
            seen: vec!["Parser".into(), "Lexer".into()],
            name: "Tokens".into(),
        };
        assert_eq!(kept.settle(Some("Tokens")), KeptName::Arrived);
        assert_eq!(kept.settle(Some("Parser")), KeptName::Unsent);
        // The rename before it arrived, and the window went before it said so.
        assert_eq!(kept.settle(Some("Lexer")), KeptName::Unsent);
        assert_eq!(kept.settle(Some("Grammar")), KeptName::Replaced);
        assert_eq!(kept.settle(Some("")), KeptName::Replaced);
        assert_eq!(kept.settle(None), KeptName::Replaced);
    }

    #[test]
    fn moves_continue_from_where_the_registry_is() {
        let kept = UnsentOrder {
            registry: Uuid::from_u128(1),
            seen: paths(&["a", "b", "c"]),
            moves: vec![step("c", Some("a"), &[]), step("a", None, &[])],
        };
        let left = |held: &[&str]| kept.projects_left(&paths(held)).map(<[_]>::len);
        assert_eq!(left(&["a", "b", "c"]), Some(2));
        assert_eq!(left(&["c", "a", "b"]), Some(1), "the first one arrived");
        assert_eq!(left(&["c", "b", "a"]), Some(0));
        assert_eq!(left(&["b", "a", "c"]), None, "moved by someone else");
        assert_eq!(left(&[]), None, "put back in its automatic order");
        // A project opened or closed since is no arrangement.
        assert_eq!(left(&["a", "new", "b", "c"]), Some(2));
        assert_eq!(left(&["c", "b", "new"]), Some(1));
    }

    #[test]
    fn a_first_arrangement_is_told_from_none() {
        let kept = UnsentOrder {
            registry: Uuid::from_u128(1),
            seen: Vec::new(),
            moves: vec![step("b", Some("a"), &["a", "b"])],
        };
        let left = |held: &[&str]| kept.projects_left(&paths(held)).map(<[_]>::len);
        assert_eq!(left(&[]), Some(1));
        assert_eq!(left(&["b", "a"]), Some(0));
        assert_eq!(left(&["a", "b"]), None);
    }

    #[test]
    fn putting_contents_back_in_order_is_kept_too() {
        let [one, two] = [(); 2].map(|()| NavigationItem::Channel(ChannelId::new()));
        let kept = UnsentOrder {
            registry: Uuid::from_u128(1),
            seen: vec![one.clone(), two.clone()],
            moves: vec![UnsentMove {
                source: None,
                before: None,
                fallback: Vec::new(),
            }],
        };
        let left = |held: &[NavigationItem]| kept.contents_left(held).map(<[_]>::len);
        assert_eq!(left(&[one.clone(), two.clone()]), Some(1));
        assert_eq!(left(&[]), Some(0));
        assert_eq!(left(&[two, one]), None);
    }
}
