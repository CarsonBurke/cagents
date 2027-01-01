//! What a new worktree would start from, said while its request is typed.
//! It reads what [`RepositoryService::resolve_worktree_request`] reads, once,
//! and follows the same order, but never asks a remote.

use super::*;
use std::collections::BTreeSet;

/// The branches a repository had when it was asked about a new worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRefs {
    /// Where to ask Git about them.
    pub directory: PathBuf,
    refs: RefListing,
    /// Only their names: a URL can hold a password, and these leave the
    /// computer for a window on another.
    remotes: Vec<RemoteRecord>,
    default_base: Option<BaseRevision>,
    /// The local branches some worktree has checked out.
    in_use: BTreeSet<String>,
    /// Local tag names (without `refs/tags/`), read without asking a remote.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    tags: BTreeSet<String>,
}

/// What a request would create.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeOutcome {
    pub start: WorktreeStart,
    /// Set when it starts at a local branch or at its copy on a remote, as
    /// last fetched, and the two are at different commits.
    pub local_copy: Option<LocalCopy>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeStart {
    /// A new branch from this branch or commit.
    NewBranch { base: String },
    /// This local branch, which exists.
    Existing { branch: String },
    /// This branch of a remote, which gets a local one.
    Remote { remote: String, branch: String },
}

impl WorktreeOutcome {
    /// Whether the branch exists, here or on a remote.
    pub fn checks_out_existing(&self) -> bool {
        !matches!(self.start, WorktreeStart::NewBranch { .. })
    }
}

/// A local branch and the remote one it is a copy of, at different commits.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocalCopy {
    /// The local one, such as `main`.
    pub local: String,
    pub oid: Oid,
    /// The remote one, such as `origin/main`.
    pub remote: String,
    pub remote_oid: Oid,
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Reads the branches `repository` has here, without asking a remote.
    pub fn worktree_refs(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeRefs, RepositoryError> {
        let discovered = self.discover(repository, cancellation)?;
        let directory = discovered.worktree_root.unwrap_or(discovered.common_dir);
        let refs = self.ref_listing(&directory, cancellation)?;
        let remotes = self.remotes(&directory, cancellation)?;
        let default_base = self
            .default_worktree_base(&directory, &refs, &remotes, cancellation)
            .ok();
        let in_use = match self.list_worktrees(&directory, cancellation) {
            Ok(worktrees) => worktrees
                .into_iter()
                .filter_map(|worktree| {
                    Some(worktree.branch?.strip_prefix("refs/heads/")?.to_owned())
                })
                .collect(),
            Err(error) if cancellation.is_cancelled() => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "the branches in use could not be read");
                BTreeSet::new()
            }
        };
        let tags = match self.tag_names(&directory, cancellation) {
            Ok(tags) => tags,
            Err(error) if cancellation.is_cancelled() => return Err(error),
            Err(error) => {
                tracing::debug!(%error, "the tags could not be read");
                BTreeSet::new()
            }
        };
        Ok(WorktreeRefs {
            directory,
            refs,
            remotes: remotes
                .into_iter()
                .map(|remote| RemoteRecord {
                    name: remote.name,
                    fetch_url: None,
                    push_url: None,
                    gh_resolved: None,
                })
                .collect(),
            default_base,
            in_use,
            tags,
        })
    }

    /// Local tag names in `directory` (without `refs/tags/`), read from local
    /// refs without asking a remote or inflating tag objects.
    fn tag_names(
        &self,
        directory: &Path,
        cancellation: &CancellationToken,
    ) -> Result<BTreeSet<String>, RepositoryError> {
        let command = self
            .git_read(
                directory,
                ["for-each-ref", "--format=%(refname)", "refs/tags"],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        Ok(output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .filter_map(|line| std::str::from_utf8(line).ok())
            .filter_map(|name| ValidatedRefName::parse(name).ok())
            .filter_map(|name| name.as_str().strip_prefix("refs/tags/").map(str::to_owned))
            .collect())
    }
}

enum PreviewBase<'a> {
    Revision(std::borrow::Cow<'a, BaseRevision>),
    Tag(&'a str),
}

impl WorktreeRefs {
    /// Up to `limit` branches to check out that `typed` could mean, the best
    /// match first. One a worktree has checked out isn't among them, as no
    /// second worktree can have it.
    pub fn checkouts_like(&self, typed: &str, limit: usize) -> Vec<String> {
        let here: HashSet<&str> = self.local_names().collect();
        // The plain name of a remote branch makes a local one that tracks it.
        let mut elsewhere: HashMap<&str, usize> = HashMap::new();
        for reference in &self.refs.remote {
            if let Some((_, name)) = configured_remote_branch(reference, &self.remotes)
                && !here.contains(name)
            {
                *elsewhere.entry(name).or_default() += 1;
            }
        }
        let names_remote = self.of_remote(typed.trim()).is_some();
        let remote = self.refs.remote.iter().filter_map(|reference| {
            let (_, name) = configured_remote_branch(reference, &self.remotes)?;
            match elsewhere.get(name)? {
                1 if !names_remote => Some(name),
                // It takes the remote's name to say which is meant.
                _ => Some(reference.name.short_name()),
            }
        });
        let local = self
            .local_names()
            .filter(|name| !self.in_use.contains(*name));
        // A typed name that exists needs no completing, in use or not.
        if here.contains(typed.trim()) {
            return Vec::new();
        }
        like(typed, local.chain(remote), limit)
    }

    /// Up to `limit` branches or tags to start from that `typed` could mean,
    /// the best match first.
    pub fn bases_like(&self, typed: &str, limit: usize) -> Vec<String> {
        let local: HashSet<&str> = self.local_names().collect();
        let remote: Vec<&str> = self
            .refs
            .remote
            .iter()
            .filter(|reference| configured_remote_branch(reference, &self.remotes).is_some())
            .map(|reference| reference.name.short_name())
            .collect();
        let remote_set: HashSet<&str> = remote.iter().copied().collect();
        let tags = self
            .tags
            .iter()
            .map(String::as_str)
            .filter(|tag| !local.contains(*tag) && !remote_set.contains(*tag));
        like(typed, self.local_names().chain(remote).chain(tags), limit)
    }

    /// Up to `limit` local or remote branch names (without remote prefix) that
    /// `typed` could mean, keeping branches checked out in worktrees and
    /// excluding tags — suited to pull request Head and Base pickers.
    pub fn pull_request_branches_like(&self, typed: &str, limit: usize) -> Vec<String> {
        let mut names: HashSet<&str> = self.local_names().collect();
        for reference in &self.refs.remote {
            if let Some((_, name)) = configured_remote_branch(reference, &self.remotes) {
                names.insert(name);
            }
        }
        like(typed, names.into_iter(), limit)
    }

    /// Whether `name` resolves to a local tag (not shadowed by a local branch).
    pub fn is_tag(&self, name: &str) -> bool {
        let name = name.trim();
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            return self.tags.contains(tag);
        }
        self.local(name).is_none() && self.tags.contains(name)
    }

    /// Whether `typed` names an existing local branch or a branch on a
    /// configured remote (including an explicit `remote/branch` spelling), so
    /// a project branch prefix must not be prepended to it.
    pub fn matches_existing(&self, typed: &str) -> bool {
        let Ok(typed) = worktree_branch_input(typed) else {
            return false;
        };
        self.of_remote(&typed).is_some()
            || self.local(&typed).is_some()
            || self.on_remotes(&typed).next().is_some()
    }

    fn local_names(&self) -> impl Iterator<Item = &str> {
        self.refs
            .local
            .iter()
            .filter_map(|local| local.name.as_str().strip_prefix("refs/heads/"))
    }

    /// What `input` and `base`, as typed, would create, or `None` where only
    /// the request itself can say or refuses.
    pub fn outcome(&self, input: &str, base: &str) -> Option<WorktreeOutcome> {
        let typed = worktree_branch_input(input).ok()?;
        let base = base.trim();
        let start = |start| WorktreeOutcome {
            start,
            local_copy: None,
        };
        let remote = |(remote, branch): (&str, &str)| WorktreeStart::Remote {
            remote: remote.to_owned(),
            branch: branch.to_owned(),
        };
        let explicit = self.of_remote(&typed);
        let existing = if let Some(named) = explicit {
            Some(start(remote(named)))
        } else if let Some(local) = self.local(&typed) {
            Some(WorktreeOutcome {
                start: WorktreeStart::Existing { branch: typed },
                local_copy: self.local_copy(local),
            })
        } else {
            let mut named = self.on_remotes(&typed);
            match (named.next(), named.next()) {
                (Some((name, _)), None) => Some(start(remote((name, &typed)))),
                (Some(_), Some(_)) => return None,
                _ => None,
            }
        };
        match existing {
            Some(existing) => base.is_empty().then_some(existing),
            None if base.is_empty() => self.new_branch(PreviewBase::Revision(
                std::borrow::Cow::Borrowed(self.default_base.as_ref()?),
            )),
            None => self.new_branch(self.base(base)?),
        }
    }

    /// A new branch from `base`.
    fn new_branch(&self, base: PreviewBase<'_>) -> Option<WorktreeOutcome> {
        let (base, local_copy) = match base {
            PreviewBase::Tag(tag) => (format!("tag {tag}"), None),
            PreviewBase::Revision(base) => match base.as_ref() {
                BaseRevision::ObjectId(oid) => (format!("commit {}", oid.get(..7)?), None),
                BaseRevision::LocalBranch(branch) => (
                    branch.as_str().to_owned(),
                    self.local_copy(self.local(branch.as_str())?),
                ),
                BaseRevision::RemoteRef(name) => {
                    let name = name.strip_prefix("refs/remotes/")?;
                    (name.to_owned(), self.copied_here(name))
                }
            },
        };
        Some(WorktreeOutcome {
            start: WorktreeStart::NewBranch { base },
            local_copy,
        })
    }

    /// The base `name` stands for, following the same precedence as
    /// [`RepositoryService::resolve_worktree_base`].
    fn base<'a>(&self, name: &'a str) -> Option<PreviewBase<'a>> {
        if is_hex_oid(name) {
            return BaseRevision::object_id(name)
                .ok()
                .map(|rev| PreviewBase::Revision(std::borrow::Cow::Owned(rev)));
        }
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            return self.tags.contains(tag).then_some(PreviewBase::Tag(tag));
        }
        let explicit_remote = name.strip_prefix("refs/remotes/");
        let local = name.strip_prefix("refs/heads/").unwrap_or(name);
        if explicit_remote.is_none() && self.local(local).is_some() {
            return ValidatedBranchName::parse(local)
                .ok()
                .map(BaseRevision::LocalBranch)
                .map(|rev| PreviewBase::Revision(std::borrow::Cow::Owned(rev)));
        }
        if name.starts_with("refs/heads/") {
            return None;
        }
        if explicit_remote.is_none() && self.tags.contains(name) {
            return Some(PreviewBase::Tag(name));
        }
        let remote_name = explicit_remote.unwrap_or(name);
        let reference = format!("refs/remotes/{remote_name}");
        self.of_remote(remote_name)?;
        self.refs
            .remote
            .iter()
            .any(|remote| remote.name.as_str() == reference)
            .then(|| BaseRevision::remote_ref(reference).ok())?
            .map(|rev| PreviewBase::Revision(std::borrow::Cow::Owned(rev)))
    }

    fn local(&self, branch: &str) -> Option<&LocalRefRecord> {
        self.refs
            .local
            .iter()
            .find(|local| local.name.as_str().strip_prefix("refs/heads/") == Some(branch))
    }

    /// `name` as a remote and its branch, when it starts with a remote.
    fn of_remote<'a>(&'a self, name: &'a str) -> Option<(&'a str, &'a str)> {
        self.remotes
            .iter()
            .filter_map(|remote| {
                let branch = name.strip_prefix(remote.name.as_str())?.strip_prefix('/')?;
                Some((remote.name.as_str(), branch))
            })
            .max_by_key(|(remote, _)| remote.len())
    }

    /// The remotes that have `branch`, as last fetched.
    fn on_remotes(&self, branch: &str) -> impl Iterator<Item = (&str, &RemoteRefRecord)> {
        self.refs.remote.iter().filter_map(move |reference| {
            let (remote, name) = configured_remote_branch(reference, &self.remotes)?;
            (name == branch).then_some((remote, reference))
        })
    }

    /// The local branch that is a copy of `remote`, such as `origin/main`.
    fn copied_here(&self, remote: &str) -> Option<LocalCopy> {
        let (_, branch) = self.of_remote(remote)?;
        self.local_copy(self.local(branch)?)
            .filter(|copy| copy.remote == remote)
    }

    /// The remote branch `local` is a copy of: of those with its name, the
    /// one it tracks, else `origin`'s, else the only one. A branch started
    /// from `origin/main` may track that under its own name, which it is no
    /// copy of.
    fn local_copy(&self, local: &LocalRefRecord) -> Option<LocalCopy> {
        let name = local.name.as_str().strip_prefix("refs/heads/")?;
        let copies = self.on_remotes(name).collect::<Vec<_>>();
        let (_, remote) = copies
            .iter()
            .find(|(_, reference)| local.upstream.as_ref() == Some(&reference.name))
            .or_else(|| copies.iter().find(|(remote, _)| *remote == "origin"))
            .or_else(|| copies.first().filter(|_| copies.len() == 1))?;
        (remote.oid != local.oid).then(|| LocalCopy {
            local: name.to_owned(),
            oid: local.oid.clone(),
            remote: remote.name.short_name().to_owned(),
            remote_oid: remote.oid.clone(),
        })
    }
}

/// The names that hold `typed`, as [`crate::search_match`] ranks them, and the
/// shorter one first among equals.
fn like<'a>(typed: &str, names: impl Iterator<Item = &'a str>, limit: usize) -> Vec<String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Vec::new();
    }
    let query = typed.to_lowercase();
    let query = crate::search_match::PreparedQuery::new(&query);
    let mut found = Vec::new();
    for name in names {
        if name == typed {
            continue;
        }
        let folded = name.to_lowercase();
        // Letters scattered over a long name are no match worth offering
        // someone who is most likely typing a new one.
        if query.contiguous_range(&folded).is_some()
            && let Some(score) = query.score(&folded)
        {
            found.push((score, name.len(), name));
        }
    }
    found.sort_unstable();
    found.truncate(limit);
    found
        .into_iter()
        .map(|(.., name)| name.to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        test_fixture::git::{git, git_output, service},
        *,
    };

    /// A clone whose `main` has a commit of its own and lacks two of
    /// `origin`'s, with `mine` here and `theirs` only there.
    fn clone(root: &Path) -> PathBuf {
        let origin = root.join("origin");
        let clone = root.join("clone");
        fs::create_dir(&origin).unwrap();
        let commit = |directory: &Path, message: &str| {
            git(directory, &["commit", "-q", "--allow-empty", "-m", message]);
        };
        git(&origin, &["init", "-q", "-b", "main"]);
        commit(&origin, "Start");
        git(
            root,
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        commit(&origin, "One");
        commit(&origin, "Two");
        git(&origin, &["branch", "theirs"]);
        git(&clone, &["branch", "mine", "origin/main"]);
        git(&clone, &["fetch", "-q"]);
        commit(&clone, "Own");
        clone
    }

    #[test]
    fn a_request_says_what_it_starts_from_and_that_a_local_base_is_stale() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone(root.path());
        let git = service();
        let token = CancellationToken::new();
        let refs = git.worktree_refs(&clone, &token).unwrap();
        let start = |branch, base| refs.outcome(branch, base).map(|outcome| outcome.start);
        let from = |base: &str| Some(WorktreeStart::NewBranch { base: base.into() });

        assert_eq!(start("new", ""), from("origin/main"));
        assert_eq!(start("two words", ""), from("origin/main"));
        assert_eq!(start("new", "origin/main"), from("origin/main"));
        assert_eq!(
            start("new", "refs/remotes/origin/main"),
            from("origin/main")
        );
        assert_eq!(start("new", "main"), from("main"));
        assert_eq!(start("new", "mine"), from("mine"));
        let head = String::from_utf8(git_output(&clone, &["rev-parse", "HEAD"])).unwrap();
        assert_eq!(
            start("new", head.trim()),
            from(&format!("commit {}", &head[..7]))
        );
        assert_eq!(
            start("mine", ""),
            Some(WorktreeStart::Existing {
                branch: "mine".into()
            })
        );
        let theirs = Some(WorktreeStart::Remote {
            remote: "origin".into(),
            branch: "theirs".into(),
        });
        assert_eq!(start("theirs", ""), theirs);
        assert_eq!(start("origin/theirs", ""), theirs);
        assert!(
            !serde_json::to_string(&refs)
                .unwrap()
                .contains(root.path().join("origin").to_str().unwrap()),
            "a remote's URL stays here"
        );
        // Refused, or known only once it is asked for.
        for (branch, base) in [
            ("", ""),
            ("a..b", ""),
            ("mine", "main"),
            ("new", "nowhere"),
            ("new", "origin/nowhere"),
        ] {
            assert_eq!(start(branch, base), None, "{branch:?} from {base:?}");
        }

        // A base says so when it and its copy differ, whichever it is.
        assert_eq!(refs.outcome("new", "mine").unwrap().local_copy, None);
        assert_eq!(
            refs.outcome("new", "origin/theirs").unwrap().local_copy,
            None
        );
        let copy = refs.outcome("new", "main").unwrap().local_copy.unwrap();
        for remote in ["", "origin/main"] {
            assert_eq!(
                refs.outcome("new", remote).unwrap().local_copy.as_ref(),
                Some(&copy)
            );
        }
        assert_eq!(copy.local, "main");
        assert_eq!(copy.remote, "origin/main");
        assert_eq!(
            git.ahead_behind(&refs.directory, &copy.oid, &copy.remote_oid, &token)
                .unwrap(),
            (1, 2)
        );
    }

    #[test]
    fn typing_finds_the_branches_it_could_mean() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone(root.path());
        let git = service();
        let token = CancellationToken::new();
        for branch in ["fix/login", "fix/login-form", "topic/login", "Login"] {
            test_fixture::git::git(&clone, &["branch", branch]);
        }
        test_fixture::git::git(
            &clone,
            &["worktree", "add", "-q", "../taken", "fix/login-form"],
        );
        let refs = git.worktree_refs(&clone, &token).unwrap();

        // `main` and `fix/login-form` are checked out already.
        assert_eq!(refs.checkouts_like("ma", 9), [""; 0]);
        assert_eq!(
            refs.checkouts_like("logi", 9),
            ["Login", "fix/login", "topic/login"]
        );
        assert_eq!(refs.checkouts_like("logi", 1), ["Login"]);
        // Only on the remote, by the name it gets here.
        assert_eq!(refs.checkouts_like("the", 9), ["theirs"]);
        assert_eq!(refs.checkouts_like("origin/th", 9), ["origin/theirs"]);
        // Git tells names apart by case.
        assert_eq!(refs.checkouts_like("login", 1), ["Login"]);
        for whole in [
            "fix/login",
            "fix/login-form",
            "theirs",
            "origin/theirs",
            " ",
            "fxlg",
        ] {
            assert_eq!(refs.checkouts_like(whole, 9), [""; 0], "{whole:?}");
        }

        // Anything can be started from.
        assert_eq!(refs.bases_like("mai", 9), ["main", "origin/main"]);
        assert_eq!(
            refs.bases_like("origin/", 9),
            ["origin/main", "origin/theirs"]
        );
        // The remote's copy may be the better one.
        assert_eq!(refs.bases_like("main", 9), ["origin/main"]);
    }

    #[test]
    fn a_preview_names_the_base_the_request_resolves_to() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone(root.path());
        let git = service();
        let token = CancellationToken::new();
        let refs = git.worktree_refs(&clone, &token).unwrap();
        for (branch, base) in [
            ("new", ""),
            ("new", "main"),
            ("new", "refs/heads/main"),
            ("new", "origin/main"),
            ("theirs", ""),
            ("mine", ""),
        ] {
            let request = git
                .resolve_worktree_request(
                    &WorktreeInput {
                        repository: clone.clone(),
                        input: branch.into(),
                        base: base.into(),
                        managed_directory: ".worktrees".into(),
                        destination: String::new(),
                        operation_id: OperationId::new(),
                    },
                    &token,
                )
                .unwrap();
            let named = match refs.outcome(branch, base).unwrap().start {
                WorktreeStart::NewBranch { base } => base,
                WorktreeStart::Existing { branch } => branch,
                WorktreeStart::Remote { remote, branch } => format!("{remote}/{branch}"),
            };
            let resolved = match request.base {
                BaseRevision::ObjectId(oid) => oid,
                BaseRevision::LocalBranch(branch) => branch.as_str().to_owned(),
                BaseRevision::RemoteRef(name) => name["refs/remotes/".len()..].to_owned(),
            };
            assert_eq!(named, resolved, "{branch:?} from {base:?}");
        }
    }

    #[test]
    fn tags_are_offered_as_bases_and_previewed_without_appearing_as_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let clone = clone(root.path());
        git(&clone, &["tag", "v1.2.0"]);
        git(&clone, &["tag", "-a", "release/2.0", "-m", "Release 2.0"]);
        // A tag sharing a name with a local branch (`mine`).
        git(&clone, &["tag", "mine"]);

        let git = service();
        let token = CancellationToken::new();
        let refs = git.worktree_refs(&clone, &token).unwrap();

        assert_eq!(refs.bases_like("v1.", 9), vec!["v1.2.0"]);
        assert!(
            refs.bases_like("rel", 9)
                .contains(&"release/2.0".to_owned())
        );
        assert!(
            refs.checkouts_like("v1.", 9).is_empty(),
            "tags are never offered as checkouts"
        );
        assert_eq!(
            refs.bases_like("min", 9)
                .iter()
                .filter(|name| name.as_str() == "mine")
                .count(),
            1,
            "a branch and tag sharing a name appear once"
        );

        assert!(refs.is_tag("v1.2.0"));
        assert!(refs.is_tag("refs/tags/v1.2.0"));
        assert!(!refs.is_tag("mine"));
        assert!(refs.is_tag("refs/tags/mine"));

        let from_tag = Some(WorktreeOutcome {
            start: WorktreeStart::NewBranch {
                base: "tag v1.2.0".into(),
            },
            local_copy: None,
        });
        assert_eq!(refs.outcome("new", "v1.2.0"), from_tag);
        assert_eq!(refs.outcome("new", "refs/tags/v1.2.0"), from_tag);
        assert_eq!(
            refs.outcome("new", "mine").map(|outcome| outcome.start),
            Some(WorktreeStart::NewBranch {
                base: "mine".into()
            })
        );
        assert_eq!(
            refs.outcome("new", "refs/tags/mine")
                .map(|outcome| outcome.start),
            Some(WorktreeStart::NewBranch {
                base: "tag mine".into()
            })
        );
        assert_eq!(refs.outcome("new", "refs/heads/v1.2.0"), None);

        assert!(refs.matches_existing("mine"));
        assert!(refs.matches_existing("theirs"));
        assert!(refs.matches_existing("origin/theirs"));
        assert!(!refs.matches_existing("new"));

        // Older wire payloads lacking the `tags` field deserialize cleanly.
        let mut value = serde_json::to_value(&refs).unwrap();
        value.as_object_mut().unwrap().remove("tags");
        let legacy: WorktreeRefs = serde_json::from_value(value).unwrap();
        assert!(!legacy.is_tag("v1.2.0"));
    }

    #[test]
    fn pull_request_branches_like_keeps_checked_out_and_excludes_tags() {
        let root = tempfile::tempdir().unwrap();
        let repo = clone(root.path());
        git(&repo, &["tag", "feat-tag"]);
        let mut refs = service()
            .worktree_refs(&repo, &CancellationToken::default())
            .unwrap();
        refs.in_use.insert("mine".into());
        let found = refs.pull_request_branches_like("mi", 10);
        assert!(found.contains(&"mine".to_owned()), "{found:?}");
        let remote_found = refs.pull_request_branches_like("thei", 10);
        assert!(
            remote_found.contains(&"theirs".to_owned()),
            "{remote_found:?}"
        );
        assert!(
            !remote_found.iter().any(|name| name.starts_with("origin/")),
            "{remote_found:?}"
        );
        let tag_found = refs.pull_request_branches_like("feat-t", 10);
        assert!(!tag_found.contains(&"feat-tag".to_owned()), "{tag_found:?}");
        assert!(
            !refs
                .pull_request_branches_like("main", 10)
                .contains(&"main".to_owned())
        );
    }
}
