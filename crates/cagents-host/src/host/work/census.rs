//! Whole-repository reads that stay cheap on very large checkouts: every
//! branch tip in one process, ahead/behind counts only for the commits a
//! caller asks about, and a worktree status that never descends into an
//! untracked or ignored tree such as `node_modules`.
use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::Duration,
};

use super::own::{Commit, Log};
use crate::{
    repository::{
        CancellationToken, GitParseError, Oid, ProcessExecutor, ProcessFailureKind,
        RepositoryError, RepositoryService, StatusSnapshot, git_read, nul_terminated_lines,
        parse_numstat, parse_status,
    },
    work::{Size, first_sentence},
};

/// One ref as `for-each-ref` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RefTip {
    /// The full ref name, such as `refs/heads/fix/login`.
    pub refname: OsString,
    pub oid: String,
}

/// Ahead/behind counts of one ref against a base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Divergence {
    pub ahead: u32,
    pub behind: u32,
}

/// Only what Git keeps in the ref itself. For anything a commit says, such as
/// its date, Git would open the commit of every branch there is.
const TIP_FORMAT: &str = "%(refname)%00%(objectname)%00";
const TIP_FIELDS: usize = 2;

fn parse_ref_tips(output: &[u8]) -> Result<Vec<RefTip>, GitParseError> {
    const FORMAT: &str = "git for-each-ref";
    let mut tips = Vec::new();
    for (index, record) in nul_terminated_lines(output).enumerate() {
        let fields = record.split(|byte| *byte == 0).collect::<Vec<_>>();
        let [refname, oid] = fields[..] else {
            return Err(malformed(
                FORMAT,
                index,
                format!("expected {TIP_FIELDS} fields, found {}", fields.len()),
            ));
        };
        if refname.is_empty() {
            return Err(malformed(FORMAT, index, "empty ref name"));
        }
        let oid = Oid::parse_object(String::from_utf8_lossy(oid).into_owned())
            .map_err(|error| malformed(FORMAT, index, error.to_string()))?;
        tips.push(RefTip {
            refname: bytes_path(refname).into_os_string(),
            oid: oid.as_str().to_owned(),
        });
    }
    Ok(tips)
}

/// Counts each of `heads` against `base` from `git rev-list --topo-order
/// --parents` of them all, which may leave out commits every one of them
/// reaches. Each commit comes after all those that descend from it, so who
/// reaches it is known by then.
fn parse_reached(
    output: &[u8],
    base: &str,
    heads: &[&str],
) -> Result<HashMap<String, Divergence>, GitParseError> {
    const FORMAT: &str = "git rev-list --parents";
    // Who reaches a commit: the base in the first bit, then each head.
    type Reached = Box<[u64]>;
    let bit = |index: usize| (index / 64, 1_u64 << (index % 64));
    let nobody = || Reached::from(vec![0; heads.len() / 64 + 1]);
    let mut waiting = HashMap::<&[u8], Reached>::new();
    for (index, tip) in std::iter::once(&base).chain(heads).enumerate() {
        let (word, mask) = bit(index);
        waiting.entry(tip.as_bytes()).or_insert_with(nobody)[word] |= mask;
    }
    let mut commits = HashMap::<Reached, u32>::new();
    for (index, line) in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let mut oids = line.split(|byte| *byte == b' ');
        let by = oids
            .next()
            .and_then(|commit| waiting.remove(commit))
            .ok_or_else(|| malformed(FORMAT, index, "a commit nothing listed reaches"))?;
        for parent in oids {
            match waiting.entry(parent) {
                hash_map::Entry::Occupied(mut known) => {
                    for (known, by) in known.get_mut().iter_mut().zip(&by) {
                        *known |= by;
                    }
                }
                hash_map::Entry::Vacant(new) => {
                    new.insert(by.clone());
                }
            }
        }
        *commits.entry(by).or_default() += 1;
    }
    Ok(heads
        .iter()
        .enumerate()
        .map(|(index, head)| {
            let (word, mask) = bit(index + 1);
            let mut counts = Divergence {
                ahead: 0,
                behind: 0,
            };
            for (by, count) in &commits {
                match (by[0] & 1 != 0, by[word] & mask != 0) {
                    (false, true) => counts.ahead += count,
                    (true, false) => counts.behind += count,
                    _ => {}
                }
            }
            ((*head).to_owned(), counts)
        })
        .collect())
}

/// Answers `(ancestor, descendant)` reachability queries from one `git rev-list
/// --topo-order --parents` walk over `descendants`, excluding `shared` commits
/// (the octopus merge-base of all ancestors and descendants in the batch).
///
/// Every commit in `shared` is an ancestor of every commit in `ancestors ∪
/// descendants`, so no commit in `ancestors \ shared` can be a proper ancestor
/// of any commit in `shared`. Consequently, `rev-list` visits every commit in
/// `ancestors \ shared` reachable from any `descendant`, propagating the exact
/// bitset of descendants that reach it.
fn parse_ancestor_reachability(
    output: &[u8],
    descendants: &[&str],
    shared: &HashSet<&[u8]>,
    pairs: &[(&str, &str)],
) -> Result<HashMap<(String, String), bool>, GitParseError> {
    const FORMAT: &str = "git rev-list --parents";
    type Reached = Box<[u64]>;
    let words = descendants.len().div_ceil(64).max(1);
    let bit = |index: usize| (index / 64, 1_u64 << (index % 64));
    let nobody = || Reached::from(vec![0; words]);

    let mut desc_index = HashMap::<&[u8], usize>::with_capacity(descendants.len());
    let mut waiting = HashMap::<&[u8], Reached>::with_capacity(descendants.len());
    for (index, descendant) in descendants.iter().enumerate() {
        desc_index.insert(descendant.as_bytes(), index);
        let (word, mask) = bit(index);
        waiting.entry(descendant.as_bytes()).or_insert_with(nobody)[word] |= mask;
    }

    let wanted_ancestors: HashSet<&[u8]> = pairs
        .iter()
        .map(|(ancestor, _)| ancestor.as_bytes())
        .filter(|ancestor| !shared.contains(*ancestor))
        .collect();
    let mut reached_by: HashMap<&[u8], Reached> = HashMap::with_capacity(wanted_ancestors.len());

    for (index, line) in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let mut oids = line.split(|byte| *byte == b' ');
        let Some(commit) = oids.next() else {
            continue;
        };
        let by = waiting
            .remove(commit)
            .ok_or_else(|| malformed(FORMAT, index, "a commit nothing listed reaches"))?;
        if wanted_ancestors.contains(commit) {
            reached_by.insert(commit, by.clone());
        }
        for parent in oids {
            match waiting.entry(parent) {
                hash_map::Entry::Occupied(mut known) => {
                    for (known, by) in known.get_mut().iter_mut().zip(&by) {
                        *known |= by;
                    }
                }
                hash_map::Entry::Vacant(new) => {
                    new.insert(by.clone());
                }
            }
        }
    }

    let mut results = HashMap::with_capacity(pairs.len());
    for &(ancestor, descendant) in pairs {
        let answer = if ancestor == descendant || shared.contains(ancestor.as_bytes()) {
            true
        } else if let (Some(by), Some(&index)) = (
            reached_by.get(ancestor.as_bytes()),
            desc_index.get(descendant.as_bytes()),
        ) {
            let (word, mask) = bit(index);
            (by[word] & mask) != 0
        } else {
            false
        };
        results.insert((ancestor.to_owned(), descendant.to_owned()), answer);
    }
    Ok(results)
}

const COMMIT_FORMAT: &str = "%H%x00%P%x00%s%x00%b%x00";
/// The longest subject kept, in characters. A message without an empty line
/// is all subject.
const SUBJECT_CHARS: usize = 240;

/// How many times a read of many heads may fail before those that fail are no
/// longer split: enough to find three bad heads among several hundred.
const MOST_FAILURES: usize = 32;

/// How many commits one read may count against the default branch. It keeps
/// their IDs well within what a command may be given as arguments, and the
/// record of which of them reaches each commit small.
pub(super) const MOST_COUNTED_TOGETHER: usize = 2048;

/// How long comparing one branch's trees may take. Others wait for it.
const SIZE_WITHIN: Duration = Duration::from_secs(30);

/// Parses [`COMMIT_FORMAT`] records.
fn parse_commits(output: &[u8]) -> Result<Vec<(String, Commit)>, GitParseError> {
    nul_terminated_lines(output)
        .enumerate()
        .map(|(index, record)| {
            let mut fields = record.splitn(4, |byte| *byte == 0);
            let (Some(oid), Some(parents), Some(subject), Some(body)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(malformed("git log", index, "expected 4 fields"));
            };
            Ok((
                String::from_utf8_lossy(oid).into_owned(),
                Commit {
                    parents: String::from_utf8_lossy(parents)
                        .split_ascii_whitespace()
                        .map(str::to_owned)
                        .collect(),
                    subject: String::from_utf8_lossy(subject)
                        .chars()
                        .map(|character| if character == '\t' { ' ' } else { character })
                        .filter(|character| !character.is_control())
                        .take(SUBJECT_CHARS)
                        .collect(),
                    summary: first_sentence(&String::from_utf8_lossy(body)),
                },
            ))
        })
        .collect()
}

/// Two whitespace-separated counts, `AHEAD BEHIND`.
fn parse_counts(field: &[u8]) -> Option<Divergence> {
    let text = std::str::from_utf8(field).ok()?;
    let mut counts = text.split_whitespace().map(|count| count.parse::<u32>());
    let (Some(Ok(ahead)), Some(Ok(behind)), None) = (counts.next(), counts.next(), counts.next())
    else {
        return None;
    };
    Some(Divergence { ahead, behind })
}

#[cfg(unix)]
fn bytes_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Keeps each argv far below `ARG_MAX`.
fn ref_batches(refs: &[OsString]) -> impl Iterator<Item = &[OsString]> {
    const BUDGET: usize = 32 * 1024;
    let mut remaining = refs;
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let mut used = 0;
        let count = remaining
            .iter()
            .take_while(|refname| {
                used += refname.len() + 1;
                used <= BUDGET
            })
            .count()
            .max(1);
        let (batch, rest) = remaining.split_at(count);
        remaining = rest;
        Some(batch)
    })
}

fn names(heads: &[OsString]) -> impl Iterator<Item = String> {
    heads.iter().map(|head| head.to_string_lossy().into_owned())
}

/// Whether a read that failed so would fail for fewer heads as well, or take
/// as long again to.
fn waits_for_later(error: &RepositoryError) -> bool {
    matches!(error, RepositoryError::Process(failure)
        if !matches!(failure.kind, ProcessFailureKind::Exit | ProcessFailureKind::OutputLimit)
            || failure.signal.is_some())
}

fn exceeds_output(error: &RepositoryError) -> bool {
    matches!(error, RepositoryError::Process(failure)
        if failure.kind == ProcessFailureKind::OutputLimit)
}

/// Reads every batch, and one that fails again in halves, so that a bad head
/// is found in a few reads and costs the others nothing. Returns the batches
/// given up on, none of which was read even in part, and why. Those are bad
/// heads, what still failed after [`MOST_FAILURES`], and everything left once
/// a failure says to stop.
fn read_in_halves<'b, T>(
    mut waiting: Vec<&'b [T]>,
    cancellation: &CancellationToken,
    mut read: impl FnMut(&'b [T]) -> Result<(), RepositoryError>,
) -> (Vec<&'b [T]>, Option<RepositoryError>) {
    let mut unread = Vec::new();
    let mut failed = None;
    let mut failures = 0;
    while let Some(batch) = waiting.pop() {
        let Err(error) = read(batch) else {
            continue;
        };
        failures += 1;
        if waits_for_later(&error) || cancellation.is_cancelled() {
            waiting.push(batch);
            failed = Some(error);
            break;
        }
        if batch.len() > 1 && failures < MOST_FAILURES {
            let (first, rest) = batch.split_at(batch.len() / 2);
            waiting.extend([rest, first]);
        } else {
            unread.push(batch);
            failed = Some(error);
        }
    }
    unread.extend(waiting);
    (unread, failed)
}

pub(super) struct Census<'a, E> {
    git: &'a RepositoryService<E>,
}

impl<'a, E: ProcessExecutor> Census<'a, E> {
    pub(super) fn new(git: &'a RepositoryService<E>) -> Self {
        Self { git }
    }

    /// Every ref matching `patterns`, in one process.
    pub(super) fn ref_tips(
        &self,
        repository: &Path,
        patterns: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RefTip>, RepositoryError> {
        self.git
            .query(
                repository,
                ["for-each-ref", &format!("--format={TIP_FORMAT}")]
                    .into_iter()
                    .chain(patterns.iter().copied())
                    .map(OsString::from),
            )
            .parse(cancellation, parse_ref_tips)
    }

    /// Ahead/behind of a single revision, such as a detached worktree's head.
    pub(super) fn revision_divergence(
        &self,
        repository: &Path,
        base: &str,
        revision: impl AsRef<OsStr>,
        cancellation: &CancellationToken,
    ) -> Result<Divergence, RepositoryError> {
        let mut range = OsString::from(format!("{base}..."));
        range.push(revision);
        let counts = self
            .git
            .query(
                repository,
                [
                    "rev-list".into(),
                    "--left-right".into(),
                    "--count".into(),
                    range,
                    "--".into(),
                ],
            )
            .local_objects()
            .parse(cancellation, |output| {
                parse_counts(output.trim_ascii())
                    .ok_or_else(|| malformed("git rev-list --count", 0, "expected two counts"))
            })?;
        // rev-list prints the base side first: BEHIND AHEAD.
        Ok(Divergence {
            ahead: counts.behind,
            behind: counts.ahead,
        })
    }

    /// Ahead/behind of each of `heads`, in three processes for every
    /// [`MOST_COUNTED_TOGETHER`]. They are commits rather than refs, since Git
    /// looks a ref up again while counting, when it may have moved. One whose
    /// history is damaged is found by halves and counted alone. All those
    /// read together are, when they are too far apart to list or the read
    /// takes too long. The result lacks heads that are not here, those Git
    /// cannot count, and any left when it was cancelled.
    pub(super) fn revisions_divergence(
        &self,
        repository: &Path,
        base: &str,
        heads: &[&str],
        cancellation: &CancellationToken,
    ) -> HashMap<String, Divergence> {
        let missing = if heads.len() > 1 {
            self.missing(repository, heads.iter().copied(), cancellation)
                .unwrap_or_else(|error| {
                    tracing::debug!(%error, "which commits are here could not be read at once");
                    BTreeSet::new()
                })
        } else {
            BTreeSet::new()
        };
        let heads = heads
            .iter()
            .copied()
            .filter(|head| !missing.contains(*head))
            .collect::<Vec<_>>();
        let mut counts = HashMap::new();
        let mut alone = Vec::new();
        let (unread, failed) = read_in_halves(
            heads.chunks(MOST_COUNTED_TOGETHER).collect(),
            cancellation,
            |batch| {
                if let [head] = batch {
                    alone.push(*head);
                    return Ok(());
                }
                match self.counted_together(repository, base, batch, cancellation) {
                    Ok(counted) => counts.extend(counted),
                    // Only a long walk ends so, and each half with an old
                    // commit in it would take one as long.
                    Err(error)
                        if !cancellation.is_cancelled()
                            && (exceeds_output(&error) || waits_for_later(&error)) =>
                    {
                        tracing::debug!(%error, commits = batch.len(), "counting commits one at a time");
                        alone.extend(batch);
                    }
                    Err(error) => return Err(error),
                }
                Ok(())
            },
        );
        alone.extend(unread.into_iter().flatten().copied());
        if let Some(error) = failed {
            tracing::debug!(%error, commits = alone.len(), "counting some commits one at a time");
        }
        for head in alone {
            if cancellation.is_cancelled() {
                break;
            }
            match self.revision_divergence(repository, base, head, cancellation) {
                Ok(count) => {
                    counts.insert(head.to_owned(), count);
                }
                Err(error) => tracing::debug!(%error, head, "a commit could not be counted"),
            }
        }
        counts
    }

    /// Ahead/behind of each of `heads`, all of which are here, in two
    /// processes. It fails when they and `base` are more commits apart than
    /// one read may list.
    fn counted_together(
        &self,
        repository: &Path,
        base: &str,
        heads: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<HashMap<String, Divergence>, RepositoryError> {
        // What all of them reach counts for none, and is most of a history.
        // Unrelated histories share nothing to leave out. This command takes
        // commits only as arguments.
        let shared = self
            .git
            .query(
                repository,
                ["merge-base", "--octopus", "--end-of-options", base]
                    .into_iter()
                    .chain(heads.iter().copied()),
            )
            .local_objects()
            .matching(cancellation)?
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let mut listed = [base]
            .into_iter()
            .chain(heads.iter().copied())
            .flat_map(|tip| [tip, "\n"])
            .collect::<String>();
        for commit in shared.lines() {
            listed.extend(["^", commit, "\n"]);
        }
        self.git
            .query(
                repository,
                ["rev-list", "--topo-order", "--parents", "--stdin"],
            )
            .local_objects()
            .stdin(listed)
            .parse(cancellation, |output| parse_reached(output, base, heads))
    }

    /// Every commit one of `heads` reaches and `base` doesn't, in as few
    /// processes as the argument budget allows. A head that is not here is
    /// passed over, and one Git fails on, such as for a damaged commit or too
    /// many long messages, costs only itself its answer. It fails when no
    /// head could be read.
    pub(super) fn commits_beyond(
        &self,
        repository: &Path,
        base: &str,
        heads: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<Log, RepositoryError> {
        let refs = heads.iter().map(OsString::from).collect::<Vec<_>>();
        let mut log = Log::default();
        let (unread, failed) =
            read_in_halves(ref_batches(&refs).collect(), cancellation, |batch| {
                log.commits
                    .extend(self.log_beyond(repository, base, batch, cancellation)?);
                Ok(())
            });
        log.unread.extend(unread.into_iter().flat_map(names));
        match failed {
            Some(error) if log.unread.len() == refs.len() => Err(error),
            Some(error) => {
                tracing::debug!(%error, heads = log.unread.len(), "the commits of some branches could not be read");
                Ok(log)
            }
            None => Ok(log),
        }
    }

    fn log_beyond(
        &self,
        repository: &Path,
        base: &str,
        heads: &[OsString],
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, Commit)>, RepositoryError> {
        self.git
            .query(
                repository,
                [
                    "log",
                    "--ignore-missing",
                    git_read::NO_SIGNATURES,
                    "--encoding=UTF-8",
                    &format!("--format={COMMIT_FORMAT}"),
                    &format!("^{base}"),
                ]
                .into_iter()
                .map(OsString::from)
                .chain(heads.iter().cloned())
                .chain(["--".into()]),
            )
            .local_objects()
            .parse(cancellation, parse_commits)
    }

    /// What the commits `head` has and `base` lacks change together. A
    /// renamed file is one file, and a binary one counts no lines.
    pub(super) fn size_beyond(
        &self,
        repository: &Path,
        base: &str,
        head: &str,
        cancellation: &CancellationToken,
    ) -> Result<Size, RepositoryError> {
        let records = self
            .git
            .query(
                repository,
                [
                    "diff",
                    "--numstat",
                    "-z",
                    "--find-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--ignore-submodules=dirty",
                    &format!("{base}...{head}"),
                    "--",
                ],
            )
            .local_objects()
            .timeout(SIZE_WITHIN)
            .parse(cancellation, parse_numstat)?;
        Ok(records.iter().fold(Size::default(), |size, record| Size {
            additions: size.additions + record.added.unwrap_or(0),
            deletions: size.deletions + record.removed.unwrap_or(0),
            files: size.files + 1,
        }))
    }

    /// Whether `ancestor` is reachable from `descendant`. A commit that is not
    /// present locally is an error, never an answer.
    pub(super) fn is_ancestor(
        &self,
        repository: &Path,
        ancestor: &str,
        descendant: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let matching = self
            .git
            .query(
                repository,
                [
                    "merge-base",
                    "--is-ancestor",
                    "--end-of-options",
                    ancestor,
                    descendant,
                ],
            )
            .local_objects()
            .matching(cancellation)?;
        Ok(matching.is_some())
    }

    /// Batched version of [`Self::is_ancestor`] for many local `(ancestor,
    /// descendant)` commit pairs, reusing bitset propagation over a single
    /// `git rev-list --topo-order --parents --stdin` pass per chunk.
    ///
    /// Fails if any commit in the batch is unreadable or the walk exceeds
    /// output/time limits, allowing the caller to fall back cleanly to
    /// individual [`Self::is_ancestor`] queries.
    pub(super) fn batch_is_ancestor(
        &self,
        repository: &Path,
        pairs: &[(&str, &str)],
        cancellation: &CancellationToken,
    ) -> Result<HashMap<(String, String), bool>, RepositoryError> {
        let mut results = HashMap::with_capacity(pairs.len());
        if pairs.is_empty() {
            return Ok(results);
        }
        // Each chunk has at most MOST_COUNTED_TOGETHER/2 pairs, keeping the
        // combined unique commit count <= MOST_COUNTED_TOGETHER for argv and
        // bitset bounds.
        let chunk_size = (MOST_COUNTED_TOGETHER / 2).max(1);
        for chunk in pairs.chunks(chunk_size) {
            let mut descendants = Vec::new();
            let mut seen_desc = HashSet::new();
            let mut all_commits = Vec::new();
            let mut seen_all = HashSet::new();
            for &(ancestor, descendant) in chunk {
                if seen_desc.insert(descendant) {
                    descendants.push(descendant);
                }
                if seen_all.insert(ancestor) {
                    all_commits.push(ancestor);
                }
                if seen_all.insert(descendant) {
                    all_commits.push(descendant);
                }
            }
            let shared_stdout = if all_commits.len() >= 2 {
                self.git
                    .query(
                        repository,
                        ["merge-base", "--octopus", "--end-of-options"]
                            .into_iter()
                            .chain(all_commits.iter().copied()),
                    )
                    .local_objects()
                    .matching(cancellation)?
                    .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let shared_commits: HashSet<&[u8]> = shared_stdout
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::as_bytes)
                .collect();
            let mut listed = descendants
                .iter()
                .flat_map(|tip| [*tip, "\n"])
                .collect::<String>();
            for commit in shared_stdout.lines().filter(|line| !line.is_empty()) {
                listed.extend(["^", commit, "\n"]);
            }
            let chunk_results = self
                .git
                .query(
                    repository,
                    ["rev-list", "--topo-order", "--parents", "--stdin"],
                )
                .local_objects()
                .stdin(listed)
                .parse(cancellation, |output| {
                    parse_ancestor_reachability(output, &descendants, &shared_commits, chunk)
                })?;
            results.extend(chunk_results);
        }
        Ok(results)
    }

    /// Whether the object `oid` is here, so Git can answer about it, rather
    /// than only on the forge, as a push from elsewhere is until fetched.
    pub(super) fn has_object(
        &self,
        repository: &Path,
        oid: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let matching = self
            .git
            .query(repository, ["cat-file", "-e", "--end-of-options", oid])
            .local_objects()
            .matching(cancellation)?;
        Ok(matching.is_some())
    }

    /// Which of `oids` are not here, asked in one process however many there
    /// are. Asking about a commit that is not here any other way is a failed
    /// command each time.
    pub(super) fn missing<'o>(
        &self,
        repository: &Path,
        oids: impl IntoIterator<Item = &'o str>,
        cancellation: &CancellationToken,
    ) -> Result<BTreeSet<String>, RepositoryError> {
        // Anything but an object's name would be read as a revision, or as
        // more than one line.
        let mut asked = String::new();
        for oid in oids {
            if !oid.is_empty() && oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                asked.push_str(oid);
                asked.push('\n');
            }
        }
        if asked.is_empty() {
            return Ok(BTreeSet::new());
        }
        let output = self
            .git
            .query(repository, ["cat-file", "--batch-check=%(objectname)"])
            .local_objects()
            .stdin(asked)
            .run(cancellation)?;
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| line.strip_suffix(" missing"))
            .map(str::to_owned)
            .collect())
    }

    /// The current branch's exact bytes, including an unborn branch. A
    /// detached head has no branch; unlike status, this read never decodes
    /// the ref name for display.
    pub(super) fn symbolic_branch(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<OsString>, RepositoryError> {
        let matching = self
            .git
            .query(worktree, ["symbolic-ref", "--quiet", "HEAD"])
            .matching(cancellation)?;
        Ok(matching.map(|output| {
            let refname = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
            let branch = refname.strip_prefix(b"refs/heads/").unwrap_or(refname);
            bytes_path(branch).into_os_string()
        }))
    }

    /// One worktree's head and changed paths, as cheaply as Git can say: no
    /// rename detection, no upstream walk, and an untracked directory is
    /// reported once rather than file by file. Ignored trees are never read.
    /// Git may refresh the daemon's private copy of the index, so a fresh
    /// checkout's files are hashed once rather than on every poll.
    pub(super) fn activity_status(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        self.git
            .query(
                worktree,
                [
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--no-ahead-behind",
                    "--untracked-files=normal",
                    "--no-renames",
                    "--ignore-submodules=dirty",
                    "-z",
                ],
            )
            .private_index(worktree, true)
            .parse(cancellation, parse_status)
    }

    /// Lines the worktree's uncommitted changes to tracked files add and
    /// remove against `HEAD`, staged and unstaged together. Binary files
    /// count no lines. An unborn branch has nothing to compare against.
    pub(super) fn uncommitted_line_totals(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<(u64, u64), RepositoryError> {
        // The status poll keeps this copy refreshed, which spares the diff
        // from hashing every racily clean file too.
        let records = self
            .git
            .query(
                worktree,
                [
                    "diff",
                    "HEAD",
                    "--numstat",
                    "-z",
                    "--no-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--ignore-submodules=dirty",
                ],
            )
            .private_index(worktree, false)
            .parse(cancellation, parse_numstat)?;
        Ok(records.iter().fold((0, 0), |(added, removed), record| {
            (
                added + record.added.unwrap_or(0),
                removed + record.removed.unwrap_or(0),
            )
        }))
    }

    /// The committer time of each of `oids`, in one process however many
    /// there are. A commit that is not here is left out, and so is one Git
    /// cannot read, such as a damaged one, which is found by halves.
    pub(super) fn commit_times(
        &self,
        repository: &Path,
        oids: &[&str],
        cancellation: &CancellationToken,
    ) -> HashMap<String, u64> {
        let mut times = HashMap::new();
        if oids.is_empty() {
            return times;
        }
        let (unread, failed) = read_in_halves(vec![oids], cancellation, |batch| {
            times.extend(self.times_of(repository, batch, cancellation)?);
            Ok(())
        });
        if let Some(error) = failed {
            let commits = unread.into_iter().flatten().count();
            tracing::debug!(%error, commits, "the dates of some commits could not be read");
        }
        times
    }

    fn times_of(
        &self,
        repository: &Path,
        oids: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<Vec<(String, u64)>, RepositoryError> {
        let output = self
            .git
            .query(
                repository,
                [
                    "log",
                    "--ignore-missing",
                    git_read::NO_SIGNATURES,
                    "--encoding=UTF-8",
                    "--no-walk=unsorted",
                    "--format=%H%x00%ct",
                    "--stdin",
                ],
            )
            .local_objects()
            .stdin(oids.iter().flat_map(|oid| [*oid, "\n"]).collect::<String>())
            .run(cancellation)?;
        Ok(output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter_map(|line| {
                let (oid, seconds) = std::str::from_utf8(line).ok()?.split_once('\0')?;
                let seconds = seconds.parse::<u64>().ok()?;
                Some((oid.to_owned(), seconds.saturating_mul(1000)))
            })
            .collect())
    }
}

fn malformed(format: &'static str, record: usize, reason: impl Into<String>) -> GitParseError {
    GitParseError::Malformed {
        format,
        record,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repository::PrivateIndexes;
    use std::{collections::BTreeMap, fs, sync::Arc};

    const A: &str = "0123456789012345678901234567890123456789";
    const B: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn malformed_ref_tips_are_refused() {
        assert!(parse_ref_tips(b"").unwrap().is_empty());
        assert!(parse_ref_tips(b"refs/heads/main\0nothex\0\n").is_err());
        assert!(parse_ref_tips(b"refs/heads/main\0\n").is_err());
        assert!(parse_ref_tips(format!("refs/heads/main\0{A}\0\0\n").as_bytes()).is_err());
    }

    #[test]
    fn ref_tips_keep_non_utf8_names_without_aliasing_supported_refs() {
        let mut output = b"refs/heads/legacy-\xff\0".to_vec();
        output.extend_from_slice(
            format!(
                "{A}\0\nrefs/heads/main\0{A}\0\n\
                 refs/heads/legacy-\u{fffd}\0{B}\0\n"
            )
            .as_bytes(),
        );
        let tips = parse_ref_tips(&output).unwrap();
        assert_eq!(tips.len(), 3);
        assert_eq!(
            tips[0].refname.as_encoded_bytes(),
            b"refs/heads/legacy-\xff"
        );
        assert_eq!(tips[0].oid, A);
        assert_eq!(tips[1].refname, "refs/heads/main");
        assert_eq!(tips[2].refname, "refs/heads/legacy-\u{fffd}");
        assert_eq!(tips[2].oid, B);
    }

    #[test]
    fn commits_reached_by_many_heads_are_counted_for_each() {
        let oid = |index: usize| format!("{index:040x}");
        // Each head adds one commit to a line the base is at the end of, and
        // leaves it one commit earlier than the head before it did.
        let (base, count) = (oid(1000), 150);
        let heads = (0..count).map(|head| oid(2000 + head)).collect::<Vec<_>>();
        let mut output = String::new();
        for (index, head) in heads.iter().enumerate() {
            output += &format!("{head} {}\n", oid(1000 - index));
        }
        for index in (1000 - count..=1000).rev() {
            output += &format!("{} {}\n", oid(index), oid(index - 1));
        }
        let mut asked = heads.iter().map(String::as_str).collect::<Vec<_>>();
        asked.push(&base);
        let counts = parse_reached(output.as_bytes(), &base, &asked).unwrap();
        for (index, head) in heads.iter().enumerate() {
            assert_eq!(
                counts[head],
                Divergence {
                    ahead: 1,
                    behind: index as u32
                }
            );
        }
        assert_eq!(
            counts[&base],
            Divergence {
                ahead: 0,
                behind: 0
            }
        );
        // A listing that is not the one asked for is not counted.
        assert!(parse_reached(format!("{A} {B}\n").as_bytes(), &base, &asked).is_err());
    }

    #[test]
    fn commits_parse_with_their_parents_and_what_their_message_says_first() {
        let output = format!(
            "{A}\0{B} {B}\0Merge\tmain\0\0\n\
             {B}\0\0{}\0Why it does. And how.\n\nMore.\n\0\n",
            "long ".repeat(100)
        );
        let commits = parse_commits(output.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].0, A);
        assert_eq!(commits[0].1.parents, [B, B]);
        assert_eq!(commits[0].1.subject, "Merge main");
        assert_eq!(commits[0].1.summary, None);
        assert_eq!(commits[1].1.parents, <[String; 0]>::default());
        assert_eq!(commits[1].1.subject.chars().count(), SUBJECT_CHARS);
        assert_eq!(commits[1].1.summary.as_deref(), Some("Why it does."));
        assert!(parse_commits(b"").unwrap().is_empty());
        assert!(parse_commits(format!("{A}\0{B}\0cut\0\n").as_bytes()).is_err());
    }

    /// Exercises the real Git commands on a branch that adds, renames and
    /// deletes, and that has since merged what landed on the default branch.
    #[test]
    fn a_branch_s_own_commits_are_read_and_measured_from_where_it_left() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=Test", "-c", "user.email=me@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let write = |name: &str, content: &[u8]| fs::write(root.join(name), content).unwrap();
        let numbered = |lines: std::ops::Range<u32>| {
            lines
                .map(|line| format!("line {line}\n"))
                .collect::<String>()
        };
        git(&["init", "-q"]);
        write("moved.txt", numbered(0..20).as_bytes());
        write("shared.txt", b"one\n");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let fork = git(&["rev-parse", "HEAD"]);

        git(&["switch", "-q", "-c", "cache"]);
        write("cache.txt", b"kept\nkept\n");
        git(&["add", "."]);
        git(&[
            "commit",
            "-q",
            "-m",
            "Add a cache",
            "-m",
            "Answers are kept. And more.",
        ]);
        let first = git(&["rev-parse", "HEAD"]);
        git(&["mv", "moved.txt", "renamed.txt"]);
        write("renamed.txt", numbered(0..19).as_bytes());
        write("picture.png", b"\0\x01\x02");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "Move it"]);
        let second = git(&["rev-parse", "HEAD"]);

        git(&["switch", "-q", "main"]);
        write("shared.txt", b"one\ntwo\n");
        git(&["commit", "-q", "-am", "landed since"]);
        let base = git(&["rev-parse", "HEAD"]);
        git(&["switch", "-q", "cache"]);
        git(&["merge", "-q", "--no-edit", "main"]);
        let head = git(&["rev-parse", "HEAD"]);

        let service = RepositoryService::system("git");
        let census = Census::new(&service);
        let cancellation = CancellationToken::new();
        // A head Git was never sent costs the others nothing.
        let commits = census
            .commits_beyond(root, &base, &[&head, A], &cancellation)
            .unwrap()
            .commits
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            commits.keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([&first, &second, &head])
        );
        assert_eq!(commits[&first].parents, [fork]);
        assert_eq!(commits[&first].subject, "Add a cache");
        assert_eq!(
            commits[&first].summary.as_deref(),
            Some("Answers are kept.")
        );
        assert_eq!(commits[&head].parents, [second.clone(), base.clone()]);

        // What the default branch gained is not the branch's, a rename is one
        // file, and a picture has no lines.
        let size = |head: &str| census.size_beyond(root, &base, head, &cancellation);
        assert_eq!(
            size(&head).unwrap(),
            Size {
                additions: 2,
                deletions: 1,
                files: 3,
            }
        );
        assert_eq!(size(&head).unwrap(), size(&second).unwrap());
        assert_eq!(size(&base).unwrap(), Size::default());
        assert!(size(A).is_err());
    }

    #[test]
    fn a_damaged_branch_costs_no_other_its_commits() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=Test", "-c", "user.email=me@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let commit = |subject: &str| {
            git(&["commit", "-q", "--allow-empty", "-m", subject]);
            git(&["rev-parse", "HEAD"])
        };
        git(&["init", "-q"]);
        let base = commit("base");
        let heads = ["a", "b", "c", "d", "e"].map(|branch| {
            git(&["switch", "-q", "-c", branch, &base]);
            let first = commit(&format!("first of {branch}"));
            (first, commit(&format!("second of {branch}")))
        });
        let (lost, damaged) = &heads[2];
        let (directory, file) = lost.split_at(2);
        fs::remove_file(root.join(".git/objects").join(directory).join(file)).unwrap();

        let service = RepositoryService::system("git");
        let census = Census::new(&service);
        let read =
            |heads: &[&str]| census.commits_beyond(root, &base, heads, &CancellationToken::new());
        let all = heads.each_ref().map(|(_, head)| head.as_str());
        let log = read(&all).unwrap();
        assert_eq!(log.unread, std::slice::from_ref(damaged));
        let found = log
            .commits
            .iter()
            .map(|(_, commit)| commit.subject.as_str())
            .collect::<BTreeSet<_>>();
        assert_eq!(found.len(), 8, "{found:?}");
        assert!(found.contains("first of a") && found.contains("second of e"));
        assert!(read(&[damaged]).is_err());
    }

    #[test]
    fn ref_batches_cover_every_ref_in_order() {
        let refs = (0..5000)
            .map(|index| OsString::from(format!("refs/heads/branch-{index:05}")))
            .collect::<Vec<_>>();
        let batches = ref_batches(&refs).collect::<Vec<_>>();
        assert!(batches.len() > 1);
        assert_eq!(batches.concat(), refs);
    }

    #[test]
    #[cfg(target_os = "linux")] // The test writes invalid UTF-8 ref names, which APFS rejects.
    fn compares_non_utf8_revision_without_aliasing_lossy_name() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[OsString]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=Test", "-c", "user.email=me@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
            output.stdout
        };
        git(&["init".into(), "-q".into()]);
        git(&[
            "commit".into(),
            "-q".into(),
            "--allow-empty".into(),
            "-m".into(),
            "base".into(),
        ]);
        let base = String::from_utf8(git(&["rev-parse".into(), "HEAD".into()]))
            .unwrap()
            .trim()
            .to_owned();
        git(&[
            "commit".into(),
            "-q".into(),
            "--allow-empty".into(),
            "-m".into(),
            "raw branch".into(),
        ]);
        let raw_ref = bytes_path(b"refs/heads/legacy-\xff").into_os_string();
        git(&["update-ref".into(), raw_ref.clone(), "HEAD".into()]);
        git(&[
            "commit".into(),
            "-q".into(),
            "--allow-empty".into(),
            "-m".into(),
            "literal branch".into(),
        ]);
        let literal_ref = OsStr::new("refs/heads/legacy-\u{fffd}");
        git(&["update-ref".into(), literal_ref.into(), "HEAD".into()]);

        let service = RepositoryService::system("git");
        let census = Census::new(&service);
        let cancellation = CancellationToken::new();
        // Distinct counts prove the Git revision argument retained the invalid byte.
        assert_eq!(
            census
                .revision_divergence(root, &base, &raw_ref, &cancellation)
                .unwrap(),
            Divergence {
                ahead: 1,
                behind: 0
            }
        );
        assert_eq!(
            census
                .revision_divergence(root, &base, literal_ref, &cancellation)
                .unwrap(),
            Divergence {
                ahead: 2,
                behind: 0
            }
        );
        assert_eq!(
            git(&[
                "for-each-ref".into(),
                "--format=%(refname)".into(),
                raw_ref.clone()
            ]),
            [raw_ref.as_encoded_bytes(), b"\n"].concat()
        );
    }

    /// The Work board takes a branch that adds no commit to the default branch
    /// for one it holds. Git must say the same of both wherever what a commit
    /// descends from is not simply what it records.
    #[test]
    fn a_commit_adds_nothing_exactly_where_the_base_holds_it() {
        let directory = tempfile::tempdir().unwrap();
        let git = |root: &Path, date: &str, arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=Test", "-c", "user.email=me@example.com"])
                .args(["-c", "init.defaultBranch=main"])
                .args(arguments)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_COMMITTER_DATE", date)
                .env("GIT_AUTHOR_DATE", date)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let origin = directory.path().join("origin");
        fs::create_dir(&origin).unwrap();
        let day = |day: i64| format!("{} +0000", 1_700_000_000 + day * 86_400);
        git(&origin, &day(0), &["init", "-q"]);
        let tree = git(&origin, &day(0), &["write-tree"]);
        let commit = |date: i64, parents: &[&str]| {
            let mut arguments = vec!["commit-tree", tree.as_str(), "-m", "a commit"];
            arguments.extend(parents.iter().flat_map(|parent| ["-p", parent]));
            git(&origin, &day(date), &arguments)
        };
        let branch = |name: &str, commit: &str| {
            git(
                &origin,
                &day(0),
                &["update-ref", &format!("refs/heads/{name}"), commit],
            );
        };
        // The default branch goes on for a while from clocks that run far
        // ahead and behind, more than a walk by date forgives.
        let root = commit(0, &[]);
        let landed = commit(900, &[&root]);
        let mut main = commit(1, &[&root, &landed]);
        for step in 0..20 {
            main = commit(if step % 7 == 0 { 800 } else { -step }, &[&main]);
        }
        let open = commit(-900, &[&landed]);
        for (name, commit) in [
            ("main", &main),
            ("root", &root),
            ("landed", &landed),
            ("open", &open),
            ("same", &main),
        ] {
            branch(name, commit);
        }
        let names = ["root", "landed", "open", "same"];
        let service = RepositoryService::system("git");
        let census = Census::new(&service);
        let cancellation = CancellationToken::new();
        // Which of the branches the default branch holds, once every way of
        // asking agrees.
        let held = |repository: &Path| {
            let tip = |name: &str| {
                git(
                    repository,
                    &day(0),
                    &["rev-parse", &format!("refs/heads/{name}")],
                )
            };
            let base = tip("main");
            let tips = names.map(tip);
            let together = census.revisions_divergence(
                repository,
                &base,
                &tips
                    .each_ref()
                    .map(String::as_str)
                    .into_iter()
                    .chain([B])
                    .collect::<Vec<_>>(),
                &cancellation,
            );
            assert!(!together.contains_key(B), "a missing commit has no counts");
            names
                .into_iter()
                .filter(|name| {
                    let head = tip(name);
                    let alone = census
                        .revision_divergence(repository, &base, &head, &cancellation)
                        .unwrap();
                    let held = census
                        .is_ancestor(repository, &head, &base, &cancellation)
                        .unwrap();
                    assert_eq!(together[&head].ahead == 0, held, "{name} among others");
                    assert_eq!(alone, together[&head], "{name} alone");
                    held
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(held(&origin), ["root", "landed", "same"]);
        git(&origin, &day(0), &["commit-graph", "write", "--reachable"]);
        assert_eq!(held(&origin), ["root", "landed", "same"]);

        // A shallow clone lacks what connects them.
        let shallow = directory.path().join("shallow");
        git(
            directory.path(),
            &day(0),
            &[
                "clone",
                "-q",
                "--bare",
                "--depth=2",
                "--no-single-branch",
                &format!("file://{}", origin.display()),
                shallow.to_str().unwrap(),
            ],
        );
        assert_eq!(held(&shallow), ["same"]);

        // A replaced commit descends from what its replacement does.
        git(&origin, &day(0), &["replace", "--graft", &main, &open]);
        assert_eq!(held(&origin), ["root", "landed", "open", "same"]);
        git(&origin, &day(0), &["replace", "-d", &main]);
        fs::write(origin.join(".git/info/grafts"), format!("{main} {root}\n")).unwrap();
        assert_eq!(held(&origin), ["root", "same"]);
    }

    /// Exercises the real Git commands against a throwaway repository with a
    /// linked worktree, a remote-tracking default branch and an ignored tree.
    #[test]
    fn census_reads_tips_divergence_status_and_the_default_branch() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        let git = |arguments: &[&str]| {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["-c", "user.name=Test", "-c", "user.email=me@example.com"])
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "init.defaultBranch=main",
                ])
                .args(arguments)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .output()
                .unwrap();
            assert!(output.status.success(), "git {arguments:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap()
        };
        git(&["init", "-q"]);
        // As in `scan`'s fixture, for the worktree added after the commit.
        git(&["config", "maintenance.auto", "false"]);
        std::fs::write(root.join("README"), "one\n").unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules/\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "one"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        let linked = directory.path().join("linked");
        git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature",
            linked.to_str().unwrap(),
        ]);
        std::fs::write(root.join("README"), "two\n").unwrap();
        git(&["commit", "-q", "-am", "two"]);
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "x").unwrap();
        std::fs::create_dir_all(root.join("scratch/deep")).unwrap();
        std::fs::write(root.join("scratch/deep/a"), "a").unwrap();
        std::fs::write(root.join("scratch/deep/b"), "b").unwrap();
        std::fs::write(root.join("README"), "three\n").unwrap();

        std::fs::write(root.join("staged"), "a\nb\n").unwrap();
        git(&["add", "staged"]);

        let service = RepositoryService::system("git");
        let census = Census::new(&service);
        let cancellation = CancellationToken::new();
        // Staged and unstaged lines count together; untracked files do not.
        assert_eq!(
            census
                .uncommitted_line_totals(&root, &cancellation)
                .unwrap(),
            (3, 1)
        );
        assert_eq!(
            census
                .uncommitted_line_totals(&linked, &cancellation)
                .unwrap(),
            (0, 0)
        );
        assert_eq!(
            service
                .default_branch_ref(&root, &cancellation)
                .unwrap()
                .as_deref(),
            Some("refs/remotes/origin/main")
        );
        let tips = census
            .ref_tips(&root, &["refs/heads"], &cancellation)
            .unwrap();
        let tip = |name: &str| {
            let tip = tips.iter().find(|tip| tip.refname == name).unwrap();
            assert_eq!(tip.oid, git(&["rev-parse", name]).trim());
            &tip.oid
        };
        let (main, feature) = (tip("refs/heads/main"), tip("refs/heads/feature"));

        assert_eq!(
            census
                .revision_divergence(&root, "refs/remotes/origin/main", main, &cancellation)
                .unwrap(),
            Divergence {
                ahead: 1,
                behind: 0
            }
        );
        assert!(
            census
                .is_ancestor(&root, "refs/remotes/origin/main", "HEAD", &cancellation)
                .unwrap()
        );
        assert!(
            !census
                .is_ancestor(&root, "HEAD", "refs/remotes/origin/main", &cancellation)
                .unwrap()
        );
        assert!(
            census.is_ancestor(&root, B, "HEAD", &cancellation).is_err(),
            "a missing commit is not an answer"
        );
        // One that is missing costs the others nothing, and with none there
        // Git dates no commit of its own choice.
        let times = |oids: &[&str]| census.commit_times(&root, oids, &cancellation);
        let made = |oid: &str| {
            let seconds = git(&["show", "-s", "--format=%ct", oid]);
            (
                oid.to_owned(),
                seconds.trim().parse::<u64>().unwrap() * 1000,
            )
        };
        assert_eq!(
            times(&[main, B, feature]),
            HashMap::from([made(main), made(feature)])
        );
        assert!(times(&[B]).is_empty());
        assert!(times(&[]).is_empty());

        let status = census.activity_status(&root, &cancellation).unwrap();
        let paths = status
            .entries
            .iter()
            .map(|entry| entry.path.as_path().to_owned())
            .collect::<BTreeSet<_>>();
        // The untracked directory is one entry and the ignored tree is absent.
        assert_eq!(
            paths,
            BTreeSet::from([
                PathBuf::from("README"),
                PathBuf::from("scratch/"),
                PathBuf::from("staged")
            ])
        );

        // A fork compares with its parent, not with itself.
        git(&["update-ref", "refs/remotes/upstream/main", "HEAD"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ]);
        assert_eq!(
            service
                .default_branch_ref(&root, &cancellation)
                .unwrap()
                .as_deref(),
            Some("refs/remotes/upstream/main")
        );
    }

    #[test]
    fn status_refreshes_a_private_index_once_and_leaves_the_real_one_alone() {
        for split in [false, true] {
            status_through_a_private_index(split);
        }
    }

    fn status_through_a_private_index(split: bool) {
        use std::process::Command;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let git = |arguments: &[&str]| {
            let mut command = Command::new("git");
            for variable in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_COMMON_DIR",
                "GIT_INDEX_FILE",
            ] {
                command.env_remove(variable);
            }
            let output = command
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .arg("-C")
                .arg(root)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(arguments)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        };
        git(&["init", "-q"]);
        if split {
            // Every write makes a new shared index, as a refresh of the copy
            // would if it were written split.
            git(&["config", "core.splitIndex", "true"]);
            git(&["config", "splitIndex.maxPercentChange", "0"]);
        }
        for name in ["a", "b", "c"] {
            fs::write(root.join(name), name.repeat(1024)).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        // As after `git worktree add`: the index is no newer than the files
        // it records, so every entry is racily clean.
        let real = root.join(".git/index");
        let checkout = fs::metadata(root.join("a")).unwrap().modified().unwrap();
        fs::File::options()
            .write(true)
            .open(&real)
            .unwrap()
            .set_modified(checkout)
            .unwrap();
        let git_directory = || {
            fs::read_dir(root.join(".git"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<BTreeSet<_>>()
        };
        let before = (fs::read(&real).unwrap(), git_directory());

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes.clone());
        let census = Census::new(&service);
        let cancellation = CancellationToken::new();
        // The first read uses the real index; the second earns a copy.
        for _ in 0..2 {
            let status = census.activity_status(root, &cancellation).unwrap();
            assert!(status.entries.is_empty(), "{:?}", status.entries);
        }
        let copy = indexes.copy(root).unwrap();
        assert!(
            fs::metadata(copy.path()).unwrap().modified().unwrap() > checkout,
            "Git rewrote the racy copy"
        );
        assert_eq!(
            (fs::read(&real).unwrap(), git_directory()),
            before,
            "nothing in the Git directory is written"
        );
        assert_eq!(fs::metadata(&real).unwrap().modified().unwrap(), checkout);
        drop(copy);

        // The copy still sees edits, and a staged change replaces the copy.
        fs::write(root.join("a"), "edited").unwrap();
        fs::write(root.join("d"), "d").unwrap();
        git(&["add", "d"]);
        let status = census.activity_status(root, &cancellation).unwrap();
        let paths = status
            .entries
            .iter()
            .map(|entry| entry.path.as_path().to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(
            paths,
            BTreeSet::from([PathBuf::from("a"), PathBuf::from("d")])
        );
        assert_eq!(
            census.uncommitted_line_totals(root, &cancellation).unwrap(),
            (2, 1)
        );
    }

    #[test]
    fn batch_is_ancestor_matches_individual_queries_across_topologies() {
        use crate::repository::test_fixture::git::{git, git_output, service};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "Test"]);
        git(root, &["config", "user.email", "test@example.com"]);
        let commit = |msg: &str, file: &str, content: &str| -> String {
            fs::write(root.join(file), content).unwrap();
            git(root, &["add", file]);
            git(root, &["commit", "-qm", msg]);
            String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
                .to_owned()
        };

        let c0 = commit("root", "a.txt", "0\n");
        let c1 = commit("main-1", "a.txt", "1\n");
        git(root, &["checkout", "-qb", "side", &c0]);
        let s1 = commit("side-1", "b.txt", "1\n");
        let s2 = commit("side-2", "b.txt", "2\n");
        git(root, &["checkout", "-q", "main"]);
        git(
            root,
            &["merge", "-q", "--no-ff", "-m", "merge-side", "side"],
        );
        let m1 = String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned();
        // Unrelated orphan history.
        git(root, &["checkout", "-q", "--orphan", "orphan"]);
        git(root, &["rm", "-rfq", "."]);
        let o1 = commit("orphan-1", "o.txt", "1\n");

        let commits = [&c0, &c1, &s1, &s2, &m1, &o1];
        let mut pairs = Vec::new();
        for a in &commits {
            for d in &commits {
                pairs.push((a.as_str(), d.as_str()));
            }
        }

        let git_service = service();
        let census = Census::new(&git_service);
        let cancel = CancellationToken::new();

        // Test both connected subgraph (exercises octopus merge-base pruning,
        // including ancestor == shared and descendant == shared) and full graph
        // including the orphan commit (empty octopus merge-base).
        let connected: Vec<(&str, &str)> = pairs
            .iter()
            .copied()
            .filter(|(a, d)| *a != o1 && *d != o1)
            .collect();
        for batch in [&connected[..], &pairs[..]] {
            let batched = census.batch_is_ancestor(root, batch, &cancel).unwrap();
            assert_eq!(batched.len(), batch.len());
            for &(a, d) in batch {
                let expected = census.is_ancestor(root, a, d, &cancel).unwrap();
                assert_eq!(
                    batched.get(&(a.to_owned(), d.to_owned())).copied(),
                    Some(expected),
                    "mismatch for ({a}, {d})"
                );
            }
        }
    }
}
