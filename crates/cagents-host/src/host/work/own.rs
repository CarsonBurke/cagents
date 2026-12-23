//! What the commits a branch adds to the default branch say about it: the
//! words its card goes by until someone writes better ones, and where those
//! commits begin.
//!
//! One `git log` reads every branch's together. They are kept by commit, so a
//! scan after a commit reads that branch's alone, and all of them again only
//! once the default branch moves, which can take some of them in.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::Arc,
};

/// A branch further ahead than this is another line of development rather
/// than a change someone can read: it keeps its name and is not measured.
/// GitHub lists no more of a pull request's commits either.
pub(super) const MOST_COMMITS: u32 = 250;

/// One commit the default branch lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Commit {
    pub parents: Vec<String>,
    pub subject: String,
    /// The first sentence of its message below the subject.
    pub summary: Option<String>,
}

/// What Git said of the commits some heads reach and the default branch lacks.
#[derive(Debug, Default)]
pub(super) struct Log {
    pub commits: Vec<(String, Commit)>,
    /// The heads whose commits could not be read.
    pub unread: Vec<String>,
}

impl FromIterator<(String, Commit)> for Log {
    fn from_iter<I: IntoIterator<Item = (String, Commit)>>(commits: I) -> Self {
        Self {
            commits: commits.into_iter().collect(),
            unread: Vec::new(),
        }
    }
}

/// The commits a branch adds, from the ones they build on to its head. A
/// fetch that moves the default branch on leaves it as it was, unless the
/// default branch took some of them in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Span {
    /// Sorted. More than one once the default branch was merged in.
    pub forks: Vec<String>,
    pub head: String,
}

/// What a branch's own commits say about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Own {
    /// The subject of the first of them.
    pub subject: Option<String>,
    /// The first sentence of that commit's message below its subject.
    pub summary: Option<String>,
    pub span: Arc<Span>,
}

/// The commits a project's branches add to its default branch.
#[derive(Debug, Default)]
pub(super) struct OwnCommits {
    base: String,
    commits: HashMap<String, Commit>,
    /// The heads Git answered for, each with whether a branch ends there.
    asked: BTreeMap<String, bool>,
    heads: HashMap<String, Own>,
}

impl OwnCommits {
    /// The commits `heads` add to `base`, reading from Git, with `log`, only
    /// those `previous` lacks. `log` lists every commit its heads reach and
    /// `base` doesn't. Each head comes with whether a branch ends there. What
    /// can't be read is read again next time, and until then the words known
    /// before stand.
    pub(super) fn read<E: std::fmt::Display>(
        previous: Option<&Arc<Self>>,
        base: &str,
        heads: BTreeMap<&str, bool>,
        log: impl FnOnce(&[&str]) -> Result<Log, E>,
    ) -> Arc<Self> {
        let kept = previous.filter(|previous| previous.base == base);
        if let Some(kept) = kept
            && kept
                .asked
                .iter()
                .map(|(head, branch)| (head.as_str(), *branch))
                .eq(heads.iter().map(|(head, branch)| (*head, *branch)))
        {
            return kept.clone();
        }
        let missing = heads
            .keys()
            .copied()
            .filter(|head| kept.is_none_or(|kept| !kept.asked.contains_key(*head)))
            .collect::<Vec<_>>();
        let read = if missing.is_empty() {
            Ok(Log::default())
        } else {
            log(&missing)
        };
        // Commits that could not be read again stay those beyond the base
        // they were read for, which the next read compares with.
        let (known, base) = match &read {
            Ok(_) => (kept, base),
            Err(_) => (previous, previous.map_or(base, |previous| &previous.base)),
        };
        let mut commits = known.map(|known| known.commits.clone()).unwrap_or_default();
        let (answered, unread) = match read {
            Ok(read) => {
                commits.extend(read.commits);
                (true, read.unread.into_iter().collect::<HashSet<_>>())
            }
            Err(error) => {
                tracing::debug!(%error, "the commits of the Work board's branches could not be read");
                (false, HashSet::new())
            }
        };
        let described = heads
            .keys()
            .filter_map(|head| {
                let own = describe(&commits, head, &heads).or_else(|| {
                    unread
                        .contains(*head)
                        .then(|| previous?.heads.get(*head).cloned())?
                })?;
                Some(((*head).to_owned(), own))
            })
            .collect::<HashMap<_, _>>();
        let mut reached = HashSet::new();
        for head in heads.keys() {
            reach(&commits, head, &mut reached, |_| {});
        }
        let reached = reached
            .into_iter()
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        commits.retain(|commit, _| reached.contains(commit));
        Arc::new(Self {
            base: base.to_owned(),
            commits,
            asked: heads
                .into_iter()
                .filter(|(head, _)| {
                    answered && !unread.contains(*head)
                        || known.is_some_and(|known| known.asked.contains_key(*head))
                })
                .map(|(head, branch)| (head.to_owned(), branch))
                .collect(),
            heads: described,
        })
    }

    /// What the commits `head` adds say, when it adds any.
    pub(super) fn of(&self, head: &str) -> Option<&Own> {
        self.heads.get(head)
    }

    /// The default branch's commit when these were read.
    pub(super) fn base(&self) -> &str {
        &self.base
    }

    pub(super) fn spans(&self) -> impl Iterator<Item = &Arc<Span>> {
        self.heads.values().map(|own| &own.span)
    }
}

/// What the commits `head` adds say about it. Its first commit names it: the
/// oldest on the line of development it is on. A branch built on another
/// starts where that one ends, or both would go by the same words.
fn describe(
    commits: &HashMap<String, Commit>,
    head: &str,
    heads: &BTreeMap<&str, bool>,
) -> Option<Own> {
    commits.get(head)?;
    let first = std::iter::successors(Some(head), |commit| {
        commits
            .get(*commit)?
            .parents
            .first()
            .map(String::as_str)
            .filter(|parent| heads.get(parent) != Some(&true))
    })
    .map_while(|commit| commits.get(commit))
    .filter(|commit| commit.parents.len() < 2 && !commit.subject.is_empty())
    .last();
    let mut forks = BTreeSet::new();
    reach(commits, head, &mut HashSet::new(), |fork| {
        forks.insert(fork.to_owned());
    });
    Some(Own {
        subject: first.map(|commit| commit.subject.clone()),
        summary: first.and_then(|commit| commit.summary.clone()),
        span: Arc::new(Span {
            forks: forks.into_iter().collect(),
            head: head.to_owned(),
        }),
    })
}

/// Adds the commits `head` reaches to `reached`, and calls `outside` with
/// each parent that is not one of `commits`.
fn reach<'a>(
    commits: &'a HashMap<String, Commit>,
    head: &str,
    reached: &mut HashSet<&'a str>,
    mut outside: impl FnMut(&'a str),
) {
    let mut waiting = commits
        .get_key_value(head)
        .into_iter()
        .filter(|(commit, _)| reached.insert(commit.as_str()))
        .collect::<Vec<_>>();
    while let Some((_, commit)) = waiting.pop() {
        for parent in &commit.parents {
            match commits.get_key_value(parent) {
                Some(known) => {
                    if reached.insert(known.0.as_str()) {
                        waiting.push(known);
                    }
                }
                None => outside(parent),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Commits by name, each with its parents. A commit's subject is its name
    /// in capitals.
    fn log(commits: &[(&str, &[&str])]) -> Log {
        commits
            .iter()
            .map(|(name, parents)| {
                (
                    (*name).to_owned(),
                    Commit {
                        parents: parents.iter().map(|parent| (*parent).to_owned()).collect(),
                        subject: name.to_uppercase(),
                        summary: Some(format!("What {name} does.")),
                    },
                )
            })
            .collect()
    }

    /// Reads branches ending at `heads`, and says which were asked for.
    fn read(
        previous: Option<&Arc<OwnCommits>>,
        base: &str,
        heads: &[&str],
        commits: &[(&str, &[&str])],
    ) -> (Arc<OwnCommits>, Vec<String>) {
        let mut asked = Vec::new();
        let heads = heads.iter().map(|head| (*head, true)).collect();
        let own = OwnCommits::read(previous, base, heads, |heads| {
            asked = heads.iter().map(|head| (*head).to_owned()).collect();
            Ok::<_, String>(log(commits))
        });
        (own, asked)
    }

    fn subject(own: &OwnCommits, head: &str) -> Option<String> {
        own.of(head)?.subject.clone()
    }

    fn forks(own: &OwnCommits, head: &str) -> Vec<String> {
        own.of(head).unwrap().span.forks.clone()
    }

    #[test]
    fn a_branch_goes_by_its_first_commit_and_starts_where_it_left() {
        let (own, asked) = read(
            None,
            "main",
            &["c"],
            &[("c", &["b"]), ("b", &["a"]), ("a", &["fork"])],
        );
        assert_eq!(asked, ["c"]);
        assert_eq!(subject(&own, "c").as_deref(), Some("A"));
        assert_eq!(
            own.of("c").unwrap().summary.as_deref(),
            Some("What a does.")
        );
        assert_eq!(forks(&own, "c"), ["fork"]);
        assert_eq!(own.of("elsewhere"), None);
    }

    #[test]
    fn a_merge_neither_names_a_branch_nor_brings_in_what_it_merged() {
        // `main` was merged in at `m`, and so was a colleague's branch `x`.
        let commits: &[(&str, &[&str])] = &[
            ("tip", &["n"]),
            ("n", &["m", "x"]),
            ("m", &["a", "later"]),
            ("x", &["earlier"]),
            ("a", &["fork"]),
        ];
        let (own, _) = read(None, "main", &["tip"], commits);
        assert_eq!(subject(&own, "tip").as_deref(), Some("A"));
        assert_eq!(forks(&own, "tip"), ["earlier", "fork", "later"]);

        // One whose first commit is itself a merge goes by the next.
        let (own, _) = read(
            None,
            "main",
            &["b"],
            &[("b", &["m"]), ("m", &["fork", "later"])],
        );
        assert_eq!(subject(&own, "b").as_deref(), Some("B"));
        let (own, _) = read(None, "main", &["m"], &[("m", &["fork", "later"])]);
        assert_eq!(subject(&own, "m"), None);
    }

    #[test]
    fn a_branch_built_on_another_goes_by_what_it_adds_to_it() {
        let commits: &[(&str, &[&str])] = &[
            ("d", &["c"]),
            ("c", &["b"]),
            ("b", &["a"]),
            ("a", &["fork"]),
        ];
        let (own, _) = read(None, "main", &["b", "d"], commits);
        assert_eq!(subject(&own, "b").as_deref(), Some("A"));
        assert_eq!(subject(&own, "d").as_deref(), Some("C"));
        // It would still land all of them.
        assert_eq!(forks(&own, "d"), ["fork"]);

        // A checkout that only looks at part of a branch is not one to build
        // on, so the branch keeps its words.
        let own = OwnCommits::read(
            None,
            "main",
            BTreeMap::from([("b", false), ("d", true)]),
            |_| Ok::<_, String>(log(commits)),
        );
        assert_eq!(subject(&own, "b").as_deref(), Some("A"));
        assert_eq!(subject(&own, "d").as_deref(), Some("A"));
    }

    #[test]
    fn only_heads_that_moved_are_read_until_the_default_branch_does() {
        let (first, asked) = read(
            None,
            "main",
            &["a", "z"],
            &[("a", &["fork"]), ("z", &["fork"])],
        );
        assert_eq!(asked, ["a", "z"]);

        let (same, asked) = read(Some(&first), "main", &["z", "a"], &[]);
        assert!(asked.is_empty());
        assert!(Arc::ptr_eq(&first, &same));

        // A commit on `a`'s branch: `a` itself is known, and still named by.
        let (second, asked) = read(
            Some(&first),
            "main",
            &["b", "z"],
            &[("b", &["a"]), ("a", &["fork"])],
        );
        assert_eq!(asked, ["b"]);
        assert_eq!(subject(&second, "b").as_deref(), Some("A"));
        assert_eq!(subject(&second, "z").as_deref(), Some("Z"));
        assert_eq!(second.of("a"), None);

        // `z` went away, and its commit with it.
        let (third, asked) = read(Some(&second), "main", &["b"], &[]);
        assert!(asked.is_empty());
        assert_eq!(third.commits.len(), 2);

        // The default branch took `a` in.
        let (moved, asked) = read(Some(&third), "main2", &["b"], &[("b", &["a"])]);
        assert_eq!(asked, ["b"]);
        assert_eq!(subject(&moved, "b").as_deref(), Some("B"));
        assert_eq!(forks(&moved, "b"), ["a"]);
    }

    #[test]
    fn a_head_git_says_nothing_about_is_not_asked_about_on_every_scan() {
        let (own, asked) = read(None, "main", &["a"], &[]);
        assert_eq!(asked, ["a"]);
        assert_eq!(own.of("a"), None);
        let (again, asked) = read(Some(&own), "main", &["a"], &[]);
        assert!(asked.is_empty());
        assert!(Arc::ptr_eq(&own, &again));
    }

    #[test]
    fn a_read_that_fails_keeps_the_words_there_were_and_is_tried_again() {
        let failed = |previous: Option<&Arc<OwnCommits>>, base: &str, heads: &[&str]| {
            let heads = heads.iter().map(|head| (*head, true)).collect();
            OwnCommits::read(previous, base, heads, |_| Err("timed out"))
        };
        let own = failed(None, "main", &["a"]);
        assert_eq!(own.of("a"), None);
        let (own, asked) = read(Some(&own), "main", &["a"], &[("a", &["fork"])]);
        assert_eq!(asked, ["a"]);
        assert_eq!(subject(&own, "a").as_deref(), Some("A"));

        // Another branch's commits could not be read: only those are missing.
        let own = failed(Some(&own), "main", &["a", "b"]);
        assert_eq!(subject(&own, "a").as_deref(), Some("A"));
        let (_, asked) = read(Some(&own), "main", &["a", "b"], &[("b", &["fork"])]);
        assert_eq!(asked, ["b"]);

        // Nor could they once the default branch had moved, which took some of
        // them in: those go with the read that says so.
        let (own, _) = read(
            Some(&own),
            "main",
            &["c"],
            &[("c", &["a"]), ("a", &["fork"])],
        );
        let own = failed(Some(&own), "main2", &["c"]);
        assert_eq!(own.base(), "main");
        assert_eq!(subject(&own, "c").as_deref(), Some("A"));
        let (own, asked) = read(Some(&own), "main2", &["c"], &[("c", &["a"])]);
        assert_eq!(asked, ["c"]);
        assert_eq!(own.base(), "main2");
        assert_eq!(subject(&own, "c").as_deref(), Some("C"));
        assert_eq!(forks(&own, "c"), ["a"]);
    }

    #[test]
    fn a_branch_that_can_t_be_read_costs_no_other_its_words() {
        let partly =
            |previous: Option<&Arc<OwnCommits>>, base: &str, commits: &[(&str, &[&str])]| {
                let heads = BTreeMap::from([("a", true), ("b", true)]);
                OwnCommits::read(previous, base, heads, |_| {
                    Ok::<_, String>(Log {
                        unread: vec!["b".into()],
                        ..log(commits)
                    })
                })
            };
        let own = partly(None, "main", &[("a", &["fork"])]);
        assert_eq!(subject(&own, "a").as_deref(), Some("A"));
        assert_eq!(own.of("b"), None);
        // It alone is asked about again.
        let (own, asked) = read(Some(&own), "main", &["a", "b"], &[("b", &["fork"])]);
        assert_eq!(asked, ["b"]);
        assert_eq!(subject(&own, "b").as_deref(), Some("B"));

        // Its words stand while it can't be read for a default branch that
        // moved, however often.
        let mut own = own;
        for base in ["main2", "main3"] {
            own = partly(Some(&own), base, &[("a", &["fork"])]);
            assert_eq!(own.base(), base);
            assert_eq!(subject(&own, "b").as_deref(), Some("B"));
        }
        let (_, asked) = read(Some(&own), "main3", &["a", "b"], &[]);
        assert_eq!(asked, ["b"]);
    }
}
