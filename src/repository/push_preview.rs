//! What a push would meet, read before a person agrees to it.

use std::os::unix::ffi::OsStrExt;

use super::*;

/// What a push of one commit would meet, read by
/// [`RepositoryService::push_preview`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPreview {
    /// The one address Git sends it to, once `pushInsteadOf` and the like
    /// are applied; `None` where there isn't exactly one. It may hold what
    /// signs in there, which a window on another computer isn't sent.
    pub address: Option<String>,
    /// None of the addresses it is sent to is the one the remote is fetched
    /// from, so its tracking branches say nothing of what is there.
    #[serde(default)]
    pub elsewhere: bool,
    pub branch: RemoteBranch,
    /// The remote's default branch, where it was asked and said.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// The submodules at commits none of their remotes has, for which the
    /// configuration has Git refuse the push.
    pub unpushed_submodules: Vec<String>,
}

/// What a remote has under the name a push updates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteBranch {
    /// Its tracking branch says, or that there is none.
    Tracked,
    /// Nothing here tracks it, as in a clone of a single branch or where
    /// pushes go elsewhere, and the remote says it is at this commit.
    At(Oid),
    /// Nothing here tracks it, and the remote says it has none.
    Absent,
    /// Nothing here tracks it, and the remote didn't say.
    Unanswered,
}

/// Why a push is refused for `submodules`, which are at commits none of their
/// remotes has.
pub fn submodules_unpushed(submodules: &[String]) -> String {
    match submodules {
        [names @ .., last] if !names.is_empty() => format!(
            "The {} and {last} submodules are at commits no remote has. Push those first",
            names.join(", ")
        ),
        names => format!(
            "The {} submodule is at a commit no remote has. Push that one first",
            names.concat()
        ),
    }
}

/// How long a remote may take to say what it has.
const REMOTE_ANSWERS: Duration = Duration::from_secs(5);

impl<E: ProcessExecutor> RepositoryService<E> {
    /// The remote the configuration has `branch` pushed to whatever it
    /// follows: `branch.<name>.pushRemote`, else `remote.pushDefault`.
    pub fn push_remote(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        if let Some(remote) = self.branch_config(worktree, branch, "pushRemote", cancellation)? {
            return Ok(Some(remote));
        }
        self.config_values(worktree, "remote.pushDefault", cancellation)
            .map(|mut values| values.pop())
    }

    /// What a push of `commit` as `request` has it would meet. It changes
    /// nothing, and asks the remote only what no tracking branch says.
    pub fn push_preview(
        &self,
        request: &PushRequest,
        commit: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<PushPreview, RepositoryError> {
        let worktree = &request.worktree;
        let remote = request.target.remote();
        let destination = request.target.remote_side_ref()?;
        let _remote = self.checked_remote(worktree, remote, cancellation)?;
        let mut destinations = self
            .push_destinations(worktree, remote, cancellation)
            .unwrap_or_default();
        let source = self.fetch_address(worktree, remote, cancellation)?;
        let elsewhere = !destinations
            .iter()
            .any(|address| same_place(address, &source));
        let address = if destinations.len() == 1 {
            destinations.pop()
        } else {
            None
        };
        let fetched =
            self.config_values(worktree, &format!("remote.{remote}.fetch"), cancellation)?;
        let branch = match &address {
            _ if !elsewhere && tracks(&fetched, destination.as_str()) => RemoteBranch::Tracked,
            Some(address) => self.branch_at(worktree, address, &destination, cancellation),
            None => RemoteBranch::Unanswered,
        };
        Ok(PushPreview {
            address: address.and_then(|address| address.into_string().ok()),
            elsewhere,
            branch,
            default_branch: None,
            unpushed_submodules: self.unpushed_submodules(
                worktree,
                remote,
                commit,
                cancellation,
            )?,
        })
    }

    /// The address `remote` is fetched from, once `insteadOf` is applied.
    fn fetch_address(
        &self,
        worktree: &Path,
        remote: &str,
        cancellation: &CancellationToken,
    ) -> Result<OsString, RepositoryError> {
        let command = self.git_read(worktree, ["remote", "get-url", "--", remote]);
        let output = self.run_checked(&command, cancellation)?;
        let address = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        Ok(OsStr::from_bytes(address).to_owned())
    }

    /// Every value of `key`, in the order Git reads them.
    pub(super) fn config_values(
        &self,
        worktree: &Path,
        key: &str,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, RepositoryError> {
        let command = self.git_read(worktree, ["config", "-z", "--get-all", key]);
        let output = self.run(&command, cancellation)?;
        if output.success {
            Ok(output
                .stdout
                .split(|byte| *byte == 0)
                .filter(|value| !value.is_empty())
                .map(|value| String::from_utf8_lossy(value).into_owned())
                .collect())
        } else if output.exit_code == Some(1) {
            Ok(Vec::new())
        } else {
            Err(git_failure(&command, output).into())
        }
    }

    /// What is at `address` under the name of `destination`, without asking
    /// the person at the computer to sign in there. An address and what its
    /// server said may hold credentials, so neither is logged.
    fn branch_at(
        &self,
        worktree: &Path,
        address: &OsStr,
        destination: &RemoteSideRef,
        cancellation: &CancellationToken,
    ) -> RemoteBranch {
        let inherited = std::env::var_os("GIT_CONFIG_COUNT");
        let Some(command) =
            self.push_endpoint_command(worktree, address, destination, inherited.as_deref())
        else {
            return RemoteBranch::Unanswered;
        };
        match self.executor.execute(
            &asking_nobody(command).timeout(REMOTE_ANSWERS),
            cancellation,
        ) {
            // How `--exit-code` says that it has no such branch.
            Ok(output) if output.exit_code == Some(2) => RemoteBranch::Absent,
            Ok(output) if output.success => {
                match parse_remote_ref_oid(&output.stdout, destination) {
                    Ok(Some(oid)) => RemoteBranch::At(oid),
                    Ok(None) => RemoteBranch::Absent,
                    Err(_) => RemoteBranch::Unanswered,
                }
            }
            _ => RemoteBranch::Unanswered,
        }
    }

    /// The default branch of what is at `address`, asked as `branch_at` asks;
    /// `None` where it has none yet or doesn't say.
    pub fn default_branch_at(
        &self,
        worktree: &Path,
        address: &str,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        let inherited = std::env::var_os("GIT_CONFIG_COUNT");
        let command = self.endpoint_command(
            worktree,
            OsStr::new(address),
            &["--symref"],
            "HEAD",
            inherited.as_deref(),
        )?;
        let output = self
            .executor
            .execute(
                &asking_nobody(command).timeout(REMOTE_ANSWERS),
                cancellation,
            )
            .ok()
            .filter(|output| output.success)?;
        // `HEAD` also finds refs that merely end in it.
        std::str::from_utf8(&output.stdout)
            .ok()?
            .lines()
            .find_map(|line| {
                line.strip_prefix("ref: refs/heads/")?
                    .strip_suffix("\tHEAD")
            })
            .map(str::to_owned)
    }

    /// The submodules for which `git push --recurse-submodules=check` refuses
    /// `commit`, found as it finds them: from the commits `remote` isn't
    /// known to have, and what each submodule's own remotes are known to
    /// have. None where the configuration doesn't ask for that check.
    fn unpushed_submodules(
        &self,
        worktree: &Path,
        remote: &str,
        commit: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<String>, RepositoryError> {
        if self.submodule_check(worktree, cancellation)? == SubmoduleCheck::Off {
            return Ok(Vec::new());
        }
        let known = format!("--remotes={remote}");
        let command = self
            .git_read(
                worktree,
                [
                    "log",
                    "--format=",
                    git_read::NO_SIGNATURES,
                    // A merge changes what it has from neither side.
                    "-c",
                    "--raw",
                    "-z",
                    "--no-abbrev",
                    "--no-renames",
                    "--ignore-submodules=none",
                    commit.as_str(),
                    "--not",
                    &known,
                    "--",
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        let mut unpushed = Vec::new();
        for (path, commits) in changed_gitlinks(&output.stdout) {
            let submodule = worktree.join(OsStr::from_bytes(&path));
            if self.lacks_remote(&submodule, &commits, cancellation)? {
                unpushed.push(String::from_utf8_lossy(&path).into_owned());
            }
        }
        Ok(unpushed)
    }

    /// Whether some of `commits` are on no remote of `submodule`. Git lets
    /// one pass that isn't checked out, follows no remote or lacks a commit.
    fn lacks_remote(
        &self,
        submodule: &Path,
        commits: &[Oid],
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        // Else Git would answer for the repository around it.
        if fs::symlink_metadata(submodule.join(".git")).is_err() {
            return Ok(false);
        }
        let read = |arguments: Vec<&str>| {
            let command = self
                .git_read(submodule, arguments)
                .env("GIT_NO_LAZY_FETCH", "1");
            let output = self.run(&command, cancellation)?;
            Ok::<_, RepositoryError>(output.success && !output.stdout.is_empty())
        };
        if !read(vec!["for-each-ref", "--count=1", "refs/remotes"])? {
            return Ok(false);
        }
        let mut arguments = vec!["rev-list", "--max-count=1"];
        arguments.extend(commits.iter().map(Oid::as_str));
        arguments.extend(["--not", "--remotes"]);
        read(arguments)
    }
}

/// Whether two addresses of a remote name one place: they are written alike,
/// or name one repository of GitHub's, as over HTTPS and SSH.
fn same_place(one: &OsStr, other: &OsStr) -> bool {
    let key = |address: &OsStr| crate::github::remote_repository_key(address.to_str()?);
    one == other
        || key(one)
            .zip(key(other))
            .is_some_and(|(one, other)| one.same_repository(&other))
}

/// `command`, which asks a remote something, failing where it would have a
/// person sign in. `GIT_TERMINAL_PROMPT` keeps Git from the terminal, but
/// neither it nor SSH from a window, which nobody at the computer expects of
/// a phone's look.
pub(super) fn asking_nobody(command: CommandSpec) -> CommandSpec {
    // Git keeps the count of its settings in the environment beside them.
    let settings = command
        .environment
        .get(OsStr::new("GIT_CONFIG_COUNT"))
        .and_then(|count| count.to_str()?.parse::<u32>().ok())
        .unwrap_or_default();
    command
        // A program that fails answers in place of one that asks.
        .env("GIT_ASKPASS", "false")
        .env("SSH_ASKPASS", "false")
        .env("SSH_ASKPASS_REQUIRE", "never")
        // Credential helpers go on giving what they have kept.
        .env("GCM_INTERACTIVE", "never")
        .env(
            format!("GIT_CONFIG_KEY_{settings}"),
            "credential.interactive",
        )
        .env(format!("GIT_CONFIG_VALUE_{settings}"), "false")
        .env("GIT_CONFIG_COUNT", (settings + 1).to_string())
        // A helper that asks all the same has no screen to do it on.
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
}

/// Whether one of a remote's `fetched` refspecs keeps what it has as
/// `reference` in a tracking branch.
fn tracks(fetched: &[String], reference: &str) -> bool {
    let names = |pattern: &str| match pattern.split_once('*') {
        Some((before, after)) => {
            reference.len() >= before.len() + after.len()
                && reference.starts_with(before)
                && reference.ends_with(after)
        }
        None => pattern == reference || reference.strip_prefix("refs/heads/") == Some(pattern),
    };
    let left_out = |refspec: &String| refspec.strip_prefix('^').is_some_and(names);
    !fetched.iter().any(left_out)
        && fetched.iter().any(|refspec| {
            let refspec = refspec.strip_prefix('+').unwrap_or(refspec);
            refspec
                .split_once(':')
                .is_some_and(|(source, kept)| !kept.is_empty() && names(source))
        })
}

/// The commits submodules are put at by the changes in `raw`, by path: the
/// `--raw -z` form, where a merge has a mode and an object for each parent
/// before its own.
fn changed_gitlinks(raw: &[u8]) -> BTreeMap<Vec<u8>, Vec<Oid>> {
    let mut changed = BTreeMap::<Vec<u8>, Vec<Oid>>::new();
    let mut fields = raw
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty());
    while let Some((entry, path)) = fields.next().zip(fields.next()) {
        let parents = entry.iter().take_while(|byte| **byte == b':').count();
        let Ok(entry) = std::str::from_utf8(&entry[parents..]) else {
            continue;
        };
        let columns: Vec<_> = entry.split(' ').collect();
        let (Some(mode), Some(oid)) = (columns.get(parents), columns.get(2 * parents + 1)) else {
            continue;
        };
        if *mode != "160000" {
            continue;
        }
        let Ok(oid) = Oid::parse_object(*oid) else {
            continue;
        };
        let commits = changed.entry(path.to_vec()).or_default();
        if !commits.contains(&oid) {
            commits.push(oid);
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_branch_is_tracked_where_a_refspec_keeps_it() {
        let tracked = |fetched: &[&str]| {
            let fetched: Vec<_> = fetched.iter().map(|&refspec| refspec.to_owned()).collect();
            tracks(&fetched, "refs/heads/feature/one")
        };
        assert!(tracked(&["+refs/heads/*:refs/remotes/origin/*"]));
        assert!(tracked(&["feature/one:refs/remotes/origin/feature/one"]));
        assert!(tracked(&[
            "+refs/heads/main:refs/remotes/origin/main",
            "+refs/heads/feature/*:refs/remotes/origin/feature/*",
        ]));
        for untracked in [
            &[][..],
            &["+refs/heads/main:refs/remotes/origin/main"],
            &["refs/heads/feature/one"],
            &[
                "+refs/heads/*:refs/remotes/origin/*",
                "^refs/heads/feature/*",
            ],
        ] {
            assert!(!tracked(untracked), "{untracked:?}");
        }
    }

    #[test]
    fn a_repository_of_githubs_is_one_place_over_https_and_ssh() {
        let same = |one: &str, other: &str| same_place(OsStr::new(one), OsStr::new(other));
        assert!(same("/srv/shop.git", "/srv/shop.git"));
        assert!(same(
            "https://github.com/acme/shop.git",
            "git@github.com:Acme/shop"
        ));
        assert!(!same(
            "https://github.com/acme/shop.git",
            "git@github.com:ada/shop.git"
        ));
        assert!(!same("/srv/shop.git", "/srv/fork.git"));
    }

    #[test]
    fn a_remote_is_asked_without_a_window() {
        let asked = asking_nobody(
            CommandSpec::new("git")
                .env("GIT_CONFIG_COUNT", "3")
                .env("GIT_CONFIG_KEY_2", "url.there.insteadOf"),
        );
        for (name, value) in [
            ("GIT_ASKPASS", "false"),
            ("SSH_ASKPASS_REQUIRE", "never"),
            ("GCM_INTERACTIVE", "never"),
            ("GIT_CONFIG_COUNT", "4"),
            ("GIT_CONFIG_KEY_2", "url.there.insteadOf"),
            ("GIT_CONFIG_KEY_3", "credential.interactive"),
            ("GIT_CONFIG_VALUE_3", "false"),
        ] {
            assert_eq!(
                asked.environment.get(OsStr::new(name)),
                Some(&OsString::from(value)),
                "{name}"
            );
        }
        for display in ["DISPLAY", "WAYLAND_DISPLAY"] {
            assert!(
                asked
                    .removed_environment
                    .iter()
                    .any(|removed| removed == display)
            );
        }
    }

    #[test]
    fn a_merge_puts_a_submodule_where_neither_side_had_it() {
        let [one, two, three] = ["1", "2", "3"].map(|digit| digit.repeat(40));
        let none = "0".repeat(40);
        let raw = [
            format!("::160000 160000 160000 {one} {two} {three} MM"),
            "lib".into(),
            format!(":100644 100644 {one} {two} M"),
            "160000".into(),
            format!(":000000 160000 {none} {one} A"),
            "lib".into(),
            format!(":160000 000000 {one} {none} D"),
            "old lib".into(),
        ]
        .join("\0")
            + "\0";
        let oid = |oid: &str| Oid::parse_object(oid).unwrap();
        assert_eq!(
            changed_gitlinks(raw.as_bytes()),
            BTreeMap::from([(b"lib".to_vec(), vec![oid(&three), oid(&one)])])
        );
        assert!(changed_gitlinks(b"").is_empty());
    }
}
