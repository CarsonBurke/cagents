//! Sidebar history needs identity and terminal state, not live check trees.
use super::*;

/// Checks GitHub doesn't date, such as a rerun of a finished one, are read
/// again at least this often.
const RELIST_AFTER: Duration = Duration::from_secs(5 * 60);
/// A probe GitHub refused, such as for a repository with issues disabled, is
/// asked again after this.
const REFUSED_FOR: Duration = Duration::from_secs(10 * 60);
/// A repository's name and owner rarely change under its remotes, and `gh
/// repo view` costs a GraphQL request.
const REPOSITORY_FOR: Duration = Duration::from_secs(60 * 60);
const RESOLUTION_FAILURE_FOR: Duration = Duration::from_secs(15);
const REPOSITORY_CACHE_CAPACITY: usize = 256;

/// How many open pull requests a project's sidebar lists, wherever its
/// repository is read.
pub const SIDEBAR_PULL_REQUEST_LIMIT: u16 = 50;

/// Whose credentials read which repository.
type ListingKey = (Option<String>, GitHubRepoKey);

/// What the sidebar last read of a repository, and the validator taken
/// before reading it.
struct Listing {
    at: Instant,
    etag: Option<String>,
    settling: bool,
    listed: SidebarListing,
}

/// A repository's pull requests as the sidebar reads them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidebarListing {
    pub pull_requests: Vec<PullRequest>,
    /// When and as whom they were read, unless the account changed meanwhile.
    pub read: Option<crate::work::Read>,
}

#[derive(Default)]
struct Listings {
    read: HashMap<ListingKey, Listing>,
    refused: HashMap<ListingKey, Instant>,
}

static LISTINGS: LazyLock<Mutex<Listings>> = LazyLock::new(Default::default);
#[derive(PartialEq, Eq)]
struct ResolutionInputs {
    remotes: Vec<crate::git::RemoteRecord>,
    ssh_hosts: BTreeMap<String, String>,
    gh: PathBuf,
    credentials: String,
    host: Option<OsString>,
    repository: Option<OsString>,
}

struct Resolution {
    started: Instant,
    finished: Instant,
    inputs: ResolutionInputs,
    result: Result<GitHubRepoKey, GitHubError>,
}

impl Resolution {
    fn is_fresh(&self) -> bool {
        let age = self.finished.elapsed();
        match &self.result {
            Ok(_) => age < REPOSITORY_FOR,
            Err(GitHubError::RateLimited { limit }) => {
                age < RESOLUTION_FAILURE_FOR && polling::now() < limit.retry_at
            }
            Err(_) => age < RESOLUTION_FAILURE_FOR,
        }
    }
}

type ResolutionKey = (PathBuf, bool);
static REPOSITORIES: LazyLock<Mutex<HashMap<ResolutionKey, Resolution>>> =
    LazyLock::new(Default::default);

const SSH_HOST_CACHE_TTL: Duration = Duration::from_secs(60);
const SSH_HOST_CACHE_CAPACITY: usize = 128;

type SshHostKey = (PathBuf, String, Option<String>, Option<u16>);
struct CachedSshHost {
    recorded_at: Instant,
    config_stamp: Vec<(PathBuf, Option<(u64, u64, i64, i64)>)>,
    hostname: Option<String>,
}
static SSH_HOSTS: LazyLock<Mutex<HashMap<SshHostKey, CachedSshHost>>> =
    LazyLock::new(Default::default);

/// Whether the sidebar's listing of a repository is still current.
pub enum SidebarProbe {
    /// GitHub says nothing changed and nothing is settling.
    Unchanged(SidebarListing),
    /// Read it, and keep the validator with what was read.
    Read(SidebarValidator),
}

/// The probe's validator, taken before a listing is read so that a change
/// landing between the two shows as a change next time.
pub struct SidebarValidator {
    key: ListingKey,
    etag: Option<String>,
    /// Whether GitHub answered the probe within a signed-in account's rate
    /// limit, which proves gh holds a token for the host without asking it.
    answered: bool,
}

const HISTORY_FIELDS: &str = "id number title state isDraft headRefName headRefOid baseRefName baseRefOid author{login} updatedAt url additions deletions changedFiles headRepository{name owner{login}} baseRepository{isFork defaultBranchRef{name}}";

/// What a project's sidebar shows of GitHub, read through its checkout's
/// remotes by [`GitHubService::read_repository`].
#[derive(Debug, Clone)]
pub struct RepositoryRead {
    pub availability: GitHubAvailability,
    /// The repository the remotes resolved to, even when reading its pull
    /// requests then failed, and whether gh answered as a signed-in account.
    pub resolved: Option<(GitHubRepoKey, bool)>,
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Reads the GitHub repository a checkout's remotes name, whether gh is
    /// signed in to it and, when it is, its sidebar's pull requests with
    /// their checks. A `revalidate` read, which a refresh makes, reuses what
    /// the last one resolved, and keeps its listing when GitHub says, for
    /// free, that nothing changed. Failing pull requests from `checked_out`
    /// branches have their checks read before others.
    pub fn read_repository(
        &self,
        checkout: &Path,
        remotes: &[crate::git::RemoteRecord],
        checked_out: &[&str],
        revalidate: bool,
        cancellation: &CancellationToken,
    ) -> RepositoryRead {
        let mut resolved = None;
        let availability = (|| {
            if !self
                .has_associated_remote(checkout, remotes, cancellation)
                .map_err(GitHubAvailability::from_error)?
            {
                return Err(GitHubAvailability::NotAssociated);
            }
            let mut reuse = revalidate;
            loop {
                let key = self
                    .resolve_repository_cached(checkout, remotes, reuse, cancellation)
                    .map_err(GitHubAvailability::from_error)?;
                let (_, authenticated) = resolved.insert((key.clone(), false));
                let validator = match self.sidebar_probe(&key, reuse, cancellation) {
                    // The probe was answered as this account, so it is signed in.
                    SidebarProbe::Unchanged(mut listed) => {
                        *authenticated = true;
                        self.refresh_listed_checks(
                            &key,
                            &mut listed.pull_requests,
                            checked_out,
                            REFRESH_CHECKS_WAIT,
                            cancellation,
                        );
                        return Ok(GitHubAvailability::ready(key, listed));
                    }
                    SidebarProbe::Read(validator) => validator,
                };
                // A probe that went unanswered, such as one GitHub refused,
                // leaves asking gh whether it is signed in at all.
                if !validator.answered {
                    let auth = self
                        .auth_status(&key, cancellation)
                        .map_err(GitHubAvailability::from_error)?;
                    match auth.state {
                        GhAuthState::Authenticated => {}
                        GhAuthState::Unchecked(detail) => {
                            return Err(GitHubAvailability::Failed { detail });
                        }
                        GhAuthState::Unauthenticated
                        | GhAuthState::Invalid
                        | GhAuthState::Unknown(_) => {
                            return Err(GitHubAvailability::Unauthenticated);
                        }
                    }
                }
                *authenticated = true;
                match self.sidebar_listing(
                    &key,
                    validator,
                    SIDEBAR_PULL_REQUEST_LIMIT,
                    checked_out,
                    cancellation,
                ) {
                    Ok(listed) => return Ok(GitHubAvailability::ready(key, listed)),
                    // Renamed since it was resolved: ask gh what it is now.
                    Err(error) if reuse && error.answers_another_repository() => reuse = false,
                    Err(error) => return Err(GitHubAvailability::from_error(error)),
                }
            }
        })()
        .unwrap_or_else(|unavailable| unavailable);
        RepositoryRead {
            availability,
            resolved,
        }
    }

    /// [`Self::resolve_repository`], remembered for the checkout's remotes
    /// and, with `reuse`, answered from that.
    pub fn resolve_repository_cached(
        &self,
        repository: &Path,
        remotes: &[crate::git::RemoteRecord],
        reuse: bool,
        cancellation: &CancellationToken,
    ) -> Result<GitHubRepoKey, GitHubError> {
        let ssh_hosts = self.ssh_hosts(repository, remotes, reuse, cancellation);
        self.resolve_with_cache(repository, remotes, ssh_hosts, reuse, false, cancellation)
    }

    /// Find the fetch remote for a review. For an SSH alias, require both
    /// its effective hostname and gh's checkout resolution to agree.
    #[doc(hidden)]
    pub fn matching_review_remote(
        &self,
        checkout: &Path,
        remotes: &[crate::git::RemoteRecord],
        key: &GitHubRepoKey,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, GitHubError> {
        if let Some(remote) = remote_for_repository(remotes, key) {
            return Ok(Some(remote));
        }
        let candidates: Vec<_> = review_aliases(remotes, key).collect();
        if candidates.is_empty() {
            return Ok(None);
        }
        let ssh_hosts = self.ssh_hosts(checkout, remotes, false, cancellation);
        let matching = preferred_remote(candidates.into_iter().filter_map(|(remote, url)| {
            let host = url.host_str()?;
            let user = (!url.username().is_empty()).then_some(url.username());
            let port = url.port();
            // gh translates just the host. Git uses the URL's user and port,
            // which can select a different destination in the SSH config.
            let hostname = if user.is_some() || port.is_some() {
                self.ssh_hostname(checkout, host, user, port, false, cancellation)?
            } else {
                ssh_hosts.get(&host.to_ascii_lowercase())?.clone()
            };
            hostname.eq_ignore_ascii_case(&key.host).then_some(remote)
        }));
        let resolved =
            self.resolve_with_cache(checkout, remotes, ssh_hosts, true, true, cancellation)?;
        Ok(matching.filter(|_| resolved.same_repository(key)))
    }

    /// The repository `remote` names, on the host GitHub knows it by. Over SSH
    /// an address may name an alias, `ssh.github.com` or a port, which say only
    /// how Git gets there.
    pub fn remote_repository(
        &self,
        checkout: &Path,
        remote: &str,
        cancellation: &CancellationToken,
    ) -> Option<GitHubRepoKey> {
        let url = remote_url(remote)?;
        let key = repository_key_from_url(&url)?;
        if url.scheme() != "ssh" {
            return Some(key);
        }
        let key = GitHubRepoKey { port: None, ..key };
        if key.host == "github.com" || OTHER_FORGES.contains(&key.host.as_str()) {
            return Some(key);
        }
        self.ssh_hostname(checkout, &key.host, None, None, true, cancellation)
            .and_then(|hostname| {
                GitHubRepoKey::new(hostname, None, key.owner.as_str(), key.name.as_str()).ok()
            })
            .or(Some(key))
    }

    /// Read the effective hostnames the same way gh does. Using these in
    /// the cache key also covers settings loaded by SSH's Include and Match.
    fn ssh_hosts(
        &self,
        checkout: &Path,
        remotes: &[crate::git::RemoteRecord],
        reuse: bool,
        cancellation: &CancellationToken,
    ) -> BTreeMap<String, String> {
        let mut hosts = BTreeMap::new();
        for remote in remotes {
            let url = [&remote.fetch_url, &remote.push_url]
                .into_iter()
                .flatten()
                .filter_map(|url| remote_url(url))
                .find(|url| repository_key_from_url(url).is_some());
            if let Some(url) = url
                && url.scheme() == "ssh"
                && let Some(host) = url.host_str()
            {
                hosts.entry(host.to_ascii_lowercase()).or_insert_with(|| {
                    self.ssh_hostname(checkout, host, None, None, reuse, cancellation)
                        .unwrap_or_else(|| host.to_owned())
                });
            }
        }
        hosts
    }

    fn ssh_hostname(
        &self,
        checkout: &Path,
        host: &str,
        user: Option<&str>,
        port: Option<u16>,
        reuse: bool,
        cancellation: &CancellationToken,
    ) -> Option<String> {
        if host.starts_with('-')
            || !host.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']')
            })
        {
            return None;
        }
        let cache_key = (
            checkout.to_path_buf(),
            host.to_ascii_lowercase(),
            user.map(str::to_owned),
            port,
        );
        let config_stamp = repo_cache::ssh_config_stamp();
        if reuse
            && !cancellation.is_cancelled()
            && let Some(cached) = lock(&SSH_HOSTS).get(&cache_key)
            && cached.recorded_at.elapsed() < SSH_HOST_CACHE_TTL
            && cached.config_stamp == config_stamp
        {
            return cached.hostname.clone();
        }
        let mut command = CommandSpec::new("ssh")
            .arg("-G")
            .cwd(checkout)
            .timeout(Duration::from_secs(5))
            .output_limits(128 * 1024, 16 * 1024);
        if let Some(user) = user {
            if !user.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'@')
            }) {
                return None;
            }
            command = command.args(["-l", user]);
        }
        if let Some(port) = port {
            command = command.arg("-p").arg(port.to_string());
        }
        let command = command.args(["--", host]);
        let output = self.executor.execute(&command, cancellation).ok()?;
        let hostname = if output.success {
            std::str::from_utf8(&output.stdout)
                .ok()
                .and_then(|stdout| {
                    stdout
                        .lines()
                        .find_map(|line| line.strip_prefix("hostname "))
                })
                .map(|hostname| {
                    if hostname.eq_ignore_ascii_case("ssh.github.com") {
                        "github.com".to_owned()
                    } else {
                        hostname.to_owned()
                    }
                })
        } else {
            None
        };
        if reuse && !cancellation.is_cancelled() {
            let mut cache = lock(&SSH_HOSTS);
            if cache.len() >= SSH_HOST_CACHE_CAPACITY && !cache.contains_key(&cache_key) {
                cache.retain(|_, entry| entry.recorded_at.elapsed() < SSH_HOST_CACHE_TTL);
                if cache.len() >= SSH_HOST_CACHE_CAPACITY {
                    cache.clear();
                }
            }
            cache.insert(
                cache_key,
                CachedSshHost {
                    recorded_at: Instant::now(),
                    config_stamp,
                    hostname: hostname.clone(),
                },
            );
        }
        hostname
    }

    fn resolve_with_cache(
        &self,
        repository: &Path,
        remotes: &[crate::git::RemoteRecord],
        ssh_hosts: BTreeMap<String, String>,
        reuse: bool,
        review: bool,
        cancellation: &CancellationToken,
    ) -> Result<GitHubRepoKey, GitHubError> {
        let started = Instant::now();
        let Ok(credentials) = crate::github_status::credential_fingerprint() else {
            return self.resolve_repository(repository, remotes, cancellation);
        };
        let inputs = ResolutionInputs {
            remotes: remotes.to_vec(),
            ssh_hosts,
            gh: self.gh.clone(),
            credentials,
            host: std::env::var_os("GH_HOST"),
            repository: std::env::var_os("GH_REPO"),
        };
        // A device confines review commands, including gh's environment.
        let cache_key = (repository.to_path_buf(), review);
        if reuse
            && !cancellation.is_cancelled()
            && let Some(resolution) = lock(&REPOSITORIES).get(&cache_key)
            && resolution.inputs == inputs
            && resolution.is_fresh()
        {
            return resolution.result.clone();
        }
        let shared = polling::shared_answers();
        let disk_key = shared.as_ref().map(|_| {
            repo_cache::fingerprint(
                repository,
                review,
                &inputs.remotes,
                &inputs.ssh_hosts,
                &inputs.gh,
                &inputs.credentials,
                inputs.host.as_deref(),
                inputs.repository.as_deref(),
            )
        });
        if reuse
            && !cancellation.is_cancelled()
            && let (Some(root), Some(key)) = (&shared, &disk_key)
        {
            let now_unix = polling::now();
            if let Some((resolved_key, expires_at)) = repo_cache::lookup(root, key, now_unix) {
                let remaining = Duration::from_secs(expires_at.saturating_sub(now_unix));
                let finished = Instant::now()
                    .checked_sub(REPOSITORY_FOR.saturating_sub(remaining))
                    .unwrap_or_else(Instant::now);
                let mut repositories = lock(&REPOSITORIES);
                repositories.insert(
                    cache_key,
                    Resolution {
                        started,
                        finished,
                        inputs,
                        result: Ok(resolved_key.clone()),
                    },
                );
                return Ok(resolved_key);
            }
        }
        let result = self
            .resolve_repository(repository, remotes, cancellation)
            .map_err(|error| match error.rate_limit() {
                Some(limit) => GitHubError::RateLimited { limit },
                None => error,
            });
        if cancellation.is_cancelled()
            || matches!(&result, Err(GitHubError::Process(failure)) if failure.kind == ProcessFailureKind::Cancelled)
        {
            return result;
        }
        if let (Ok(resolved_key), Some(root), Some(key)) = (&result, &shared, disk_key) {
            let now_unix = polling::now();
            let _ = repo_cache::record(
                root,
                key,
                resolved_key,
                now_unix,
                now_unix.saturating_add(REPOSITORY_FOR.as_secs()),
            );
        }
        let mut repositories = lock(&REPOSITORIES);
        repositories.retain(|_, resolution| resolution.is_fresh());
        if let Some(previous) = repositories.get(&cache_key) {
            if previous.started > started {
                return result;
            }
        } else if repositories.len() >= REPOSITORY_CACHE_CAPACITY
            && let Some(oldest) = repositories
                .iter()
                .min_by_key(|(_, resolution)| resolution.finished)
                .map(|(path, _)| path.clone())
        {
            repositories.remove(&oldest);
        }
        repositories.insert(
            cache_key,
            Resolution {
                started,
                finished: Instant::now(),
                inputs,
                result: result.clone(),
            },
        );
        result
    }

    /// Asks GitHub, for free when nothing changed, whether any of the
    /// repository's issues and pull requests changed since the sidebar last
    /// read it. A pull request's `updatedAt` moves with pushes, reviews,
    /// review requests, comments, edits, merges and closes, but not with its
    /// checks, so a listing whose checks are settling is read again anyway,
    /// as is one `RELIST_AFTER` old, or one whose passing checks another read
    /// has since found otherwise. Without `reuse` the listing is read
    /// regardless, and the probe supplies the validator the next compares
    /// with.
    pub fn sidebar_probe(
        &self,
        repository: &GitHubRepoKey,
        reuse: bool,
        cancellation: &CancellationToken,
    ) -> SidebarProbe {
        let key = (
            crate::github_status::credential_fingerprint().ok(),
            repository.clone(),
        );
        let (previous_probe, current) = {
            let listings = lock(&LISTINGS);
            if let Some(&at) = listings.refused.get(&key)
                && at.elapsed() < REFUSED_FOR
            {
                return SidebarProbe::Read(SidebarValidator {
                    key,
                    etag: None,
                    answered: false,
                });
            }
            match listings.read.get(&key) {
                Some(listing) => (
                    ProbeState::from_etag(listing.etag.clone()),
                    (reuse && listing.at.elapsed() < RELIST_AFTER && !listing.settling)
                        .then(|| listing.listed.clone()),
                ),
                None => (ProbeState::Unknown, None),
            }
        };
        let (previous_probe, current) = if matches!(previous_probe, ProbeState::Unknown)
            && !cancellation.is_cancelled()
            && let (Some(credential), Some(root)) = (key.0.as_deref(), polling::shared_answers())
        {
            let now_unix = polling::now();
            let disk_key = repo_cache::listing_fingerprint(credential, repository);
            if let Some(cached) =
                repo_cache::lookup_listing(&root, &disk_key, now_unix, REPOSITORY_FOR.as_secs())
            {
                let age = Duration::from_secs(now_unix.saturating_sub(cached.listed_at));
                let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                let probe = ProbeState::from_etag(cached.etag.clone());
                let usable = (reuse && age < RELIST_AFTER && !cached.settling)
                    .then(|| cached.listed.clone());
                lock(&LISTINGS).read.entry(key.clone()).or_insert(Listing {
                    at,
                    etag: cached.etag,
                    settling: cached.settling,
                    listed: cached.listed,
                });
                (probe, usable)
            } else {
                (previous_probe, current)
            }
        } else {
            (previous_probe, current)
        };
        let path = issues_probe_path(repository, None, 1);
        let (etag, answered) = match self.probe_conditional(
            repository,
            &path,
            &previous_probe,
            REFUSED_FOR,
            cancellation,
        ) {
            ProbeOutcome::NotModified(state) => {
                match current.filter(|listed| !passing_checks_changed(&key, listed)) {
                    Some(mut listed) => {
                        if let Some(read) = &mut listed.read {
                            read.at_unix_ms = read.at_unix_ms.max(unix_ms());
                        }
                        return SidebarProbe::Unchanged(listed);
                    }
                    None => (state.into_etag(), true),
                }
            }
            ProbeOutcome::Modified {
                state, signed_in, ..
            } => (state.into_etag(), signed_in),
            ProbeOutcome::Unavailable { refused_now, .. } => {
                if refused_now {
                    lock(&LISTINGS).refused.insert(key.clone(), Instant::now());
                }
                (None, false)
            }
            // Out of quota, deferred or unreachable: the validator is older
            // than the listing about to be read, so it still serves.
            ProbeOutcome::Failed(state) => (state.into_etag(), false),
        };
        SidebarProbe::Read(SidebarValidator {
            key,
            etag,
            answered,
        })
    }

    /// The open page and recent history, kept with `validator`. See
    /// [`Self::read_repository`] for `checked_out`.
    pub fn sidebar_listing(
        &self,
        repository: &GitHubRepoKey,
        validator: SidebarValidator,
        limit: u16,
        checked_out: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<SidebarListing, GitHubError> {
        let at = Instant::now();
        let at_unix_ms = unix_ms();
        let (mut pull_requests, history) = self.sidebar_pages(repository, limit, cancellation)?;
        // By GitHub's summary alone: a check still running over a replaced one
        // is remembered for a while, so listing again sooner shows no more.
        let settling = checks_settling(&pull_requests);
        // An open row GitHub calls failing has its checks listed, in a short
        // read of their own, since that can be over one a later run replaced.
        self.list_failing_checks_first(
            repository,
            &mut pull_requests,
            checked_out,
            REFRESH_CHECKS_WAIT,
            cancellation,
        );
        append_recent_history(&mut pull_requests, history);
        // Read as another account than it would be kept for.
        let switched = crate::github_status::credential_fingerprint().ok() != validator.key.0;
        let read = (validator.key.0.as_deref().filter(|_| !switched))
            .map(|credential| crate::work::Read::new(credential, at_unix_ms));
        let shared_write = (!switched)
            .then(|| {
                let credential = validator.key.0.as_deref()?;
                let root = polling::shared_answers()?;
                Some((
                    root,
                    repo_cache::listing_fingerprint(credential, &validator.key.1),
                    repo_cache::CachedSidebarListing {
                        listed_at: polling::now(),
                        etag: validator.etag.clone(),
                        settling,
                        listed: SidebarListing {
                            pull_requests: pull_requests.clone(),
                            read,
                        },
                    },
                ))
            })
            .flatten();
        {
            let mut listings = lock(&LISTINGS);
            listings
                .read
                .retain(|_, listing| listing.at.elapsed() < REPOSITORY_FOR);
            listings.refused.retain(|_, at| at.elapsed() < REFUSED_FOR);
            if !switched {
                listings.read.insert(
                    validator.key,
                    Listing {
                        at,
                        etag: validator.etag,
                        settling,
                        listed: SidebarListing {
                            pull_requests: pull_requests.clone(),
                            read,
                        },
                    },
                );
            }
        }
        if let Some((root, disk_key, cached)) = shared_write {
            let now_unix = cached.listed_at;
            let _ = repo_cache::record_listing(
                &root,
                disk_key,
                cached,
                now_unix,
                REPOSITORY_FOR.as_secs(),
            );
            super::record_discovered_pull_requests(
                repository,
                pull_requests.iter(),
                at_unix_ms / 1000,
                cancellation,
            );
        }
        Ok(SidebarListing {
            pull_requests,
            read,
        })
    }

    /// The open pull requests with their aggregate check state, and recent
    /// history in any state without it, in one request. Each page is one
    /// connection of at most a hundred nodes, so at the sidebar's limit the
    /// pair costs the single point either did alone. One request also fails
    /// as one, so an error in either page shows neither.
    /// Check details are loaded by the inspector when the person opens the
    /// pull request, and history rows, which also hold open ones, must not
    /// replace the open page's.
    pub fn sidebar_pages(
        &self,
        repository: &GitHubRepoKey,
        limit: u16,
        cancellation: &CancellationToken,
    ) -> Result<(Vec<PullRequest>, Vec<PullRequest>), GitHubError> {
        let query = format!(
            "query SidebarPullRequests($owner:String!,$name:String!,$limit:Int!){{rateLimit{{cost}} repository(owner:$owner,name:$name){{open:pullRequests(first:$limit,states:OPEN,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{{BROWSER_PULL_REQUEST_FIELDS}}}}} history:pullRequests(first:$limit,orderBy:{{field:CREATED_AT,direction:DESC}}){{nodes{{{HISTORY_FIELDS}}}}}}}}}"
        );
        let data = self.graphql(
            repository,
            &query,
            vec![
                ("owner", repository.owner.as_str().into()),
                ("name", repository.name.as_str().into()),
                ("limit", GraphQlValue::Int(limit.clamp(1, 100).into())),
            ],
            cancellation,
        )?;
        let page = |name: &str| {
            data.pointer(&format!("/repository/{name}/nodes"))
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| {
                    GitHubError::Inspection("GitHub returned no sidebar pull requests".into())
                })?
                .iter()
                .cloned()
                .map(|node| decode_browser_pull_request(node, repository))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok((page("open")?, page("history")?))
    }
}

/// Whether another read, such as a page's or the daemon's, has since found
/// checks that `listed` shows as passed running or failed, as when they are
/// run again. [`GitHubService::refresh_listed_checks`] reads those it lists
/// one by one.
fn passing_checks_changed(key: &ListingKey, listed: &SidebarListing) -> bool {
    use crate::work::CheckOutcome;
    let (Some(credential), Some(read), Some(root)) =
        (key.0.as_deref(), listed.read, polling::shared_answers())
    else {
        return false;
    };
    let shared = listed
        .pull_requests
        .iter()
        .filter(|row| {
            row.state.0 == "OPEN"
                && row.checks_read_at.is_none()
                && row.check_outcome() == Some(CheckOutcome::Passing)
        })
        .filter_map(|row| {
            Some(repo_cache::branch_head_fingerprint(
                credential,
                &key.1,
                &row.head_repository_key()?,
                &row.head_ref_name,
                &row.head_ref_oid,
            ))
        })
        .collect::<Vec<_>>();
    repo_cache::lookup_branch_heads(&root, &shared, polling::now())
        .into_iter()
        .flatten()
        .filter(|since| since.recorded_at.saturating_mul(1000) > read.at_unix_ms)
        .filter_map(|since| since.pull_request)
        .any(|row| {
            // GitHub's verdict can pass over a check that failed.
            row.status_check_state
                .as_ref()
                .is_none_or(|verdict| verdict.0 != "SUCCESS")
                && matches!(
                    row.check_outcome(),
                    Some(CheckOutcome::Pending | CheckOutcome::Failing | CheckOutcome::Cancelled)
                )
        })
}

/// The repository's most recently updated issue or pull request, whose
/// validator moves with a change to any of them.
pub(super) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The open page owns live checks. A history read also contains open rows, so
/// replacing duplicates would erase their check and review state.
pub fn append_recent_history(open: &mut Vec<PullRequest>, history: Vec<PullRequest>) {
    for entry in history {
        if !open.iter().any(|current| current.number == entry.number) {
            open.push(entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers the repository probe by validator, gh's sign-in and the
    /// sidebar's listing, naming each call.
    struct Forge {
        /// The repository's owner, a test's own so their listings stay apart.
        owner: &'static str,
        etag: Mutex<&'static str>,
        checks: Mutex<&'static str>,
        /// What GitHub says of merging once the cancelled check's later run
        /// passed. `None` while that still runs.
        rerun: Mutex<Option<&'static str>>,
        /// How the probe fails, if it does: a status line.
        fails: Mutex<Option<&'static str>>,
        resolution_error: Mutex<Option<&'static str>>,
        /// The hourly limit the probe answers within: 60 when gh sent no
        /// token.
        rate_limit: Mutex<u32>,
        /// Why gh can't say the token holds, if it can't.
        sign_in_error: Mutex<Option<&'static str>>,
        calls: Mutex<Vec<&'static str>>,
    }

    impl Forge {
        fn new() -> Arc<Self> {
            Self::owned_by("sidebar-probe")
        }

        fn owned_by(owner: &'static str) -> Arc<Self> {
            Arc::new(Self {
                owner,
                etag: Mutex::new("W/\"1\""),
                checks: Mutex::new("SUCCESS"),
                rerun: Mutex::default(),
                fails: Mutex::default(),
                resolution_error: Mutex::default(),
                rate_limit: Mutex::new(5000),
                sign_in_error: Mutex::default(),
                calls: Mutex::default(),
            })
        }
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let output = |success, stdout: String| {
                Ok(ProcessOutput {
                    success,
                    exit_code: Some(if success { 0 } else { 1 }),
                    signal: None,
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                })
            };
            if arguments.iter().any(|argument| argument == "view") {
                self.calls.lock().unwrap().push("resolve");
                if let Some(message) = *self.resolution_error.lock().unwrap() {
                    return Ok(ProcessOutput {
                        success: false,
                        exit_code: Some(4),
                        signal: None,
                        stdout: vec![],
                        stderr: message.as_bytes().to_vec(),
                    });
                }
                let owner = self.owner;
                return output(
                    true,
                    format!(
                        r#"{{"nameWithOwner":"{owner}/repo","url":"https://github.com/{owner}/repo"}}"#
                    ),
                );
            }
            if arguments.iter().any(|argument| argument == "auth") {
                self.calls.lock().unwrap().push("auth");
                if let Some(error) = *self.sign_in_error.lock().unwrap() {
                    let body = serde_json::json!({"hosts": {"github.com": [{
                        "state": "error", "error": error, "active": true,
                        "host": "github.com", "login": "reader",
                    }]}});
                    return output(true, body.to_string());
                }
                return output(
                    true,
                    r#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"reader","tokenSource":"keyring","gitProtocol":"https"}]}}"#
                        .into(),
                );
            }
            if arguments
                .iter()
                .any(|argument| argument.starts_with("query=query CagentsNumbered("))
            {
                self.calls.lock().unwrap().push("checks");
                // A cancelled check and its replacement.
                let rerun = *self.rerun.lock().unwrap();
                let run = |status: &str, conclusion: Option<&str>, minute: u8| {
                    serde_json::json!({
                        "__typename": "CheckRun", "name": "test", "status": status,
                        "conclusion": conclusion, "detailsUrl": null,
                        "startedAt": format!("2026-01-01T00:0{minute}:00Z"),
                        "completedAt": null,
                        "checkSuite": {"workflowRun": {
                            "event": "push", "workflow": {"name": "CI"},
                        }},
                    })
                };
                let body = serde_json::json!({"data": {"repository": {"p0": {
                    "__typename": "PullRequest",
                    "number": 1, "title": "t", "state": "OPEN", "isDraft": false,
                    "headRefName": "b", "headRefOid": "a", "baseRefName": "main",
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "url": format!("https://github.com/{}/repo/pull/1", self.owner),
                    "headRepository": {"name": "repo", "owner": {"login": self.owner}},
                    "mergeStateStatus": rerun.unwrap_or("UNSTABLE"),
                    "commits": {"nodes": [{"commit": {"statusCheckRollup": {
                        "state": "FAILURE",
                        "contexts": {
                            "totalCount": 2,
                            "nodes": [
                                run("COMPLETED", Some("CANCELLED"), 1),
                                match rerun {
                                    Some(_) => run("COMPLETED", Some("SUCCESS"), 2),
                                    None => run("IN_PROGRESS", None, 2),
                                },
                            ],
                            "pageInfo": {"hasNextPage": false, "endCursor": null},
                        },
                    }}}]},
                }}}});
                return output(true, body.to_string());
            }
            if arguments.iter().any(|argument| argument == "graphql") {
                self.calls.lock().unwrap().push("listing");
                let open = serde_json::json!([{
                    "number": 1, "title": "t", "state": "OPEN", "isDraft": false,
                    "headRefName": "b", "headRefOid": "a", "baseRefName": "main",
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "url": format!("https://github.com/{}/repo/pull/1", self.owner),
                    "headRepository": {"name": "repo", "owner": {"login": self.owner}},
                    "commits": {"nodes": [{"commit": {"statusCheckRollup": {
                        "state": *self.checks.lock().unwrap()
                    }}}]},
                }]);
                let body = serde_json::json!({"data": {"repository": {
                    "open": {"nodes": open},
                    "history": {"nodes": []},
                }}});
                return output(true, body.to_string());
            }
            self.calls.lock().unwrap().push("probe");
            assert_eq!(
                *arguments.last().unwrap(),
                format!(
                    "repos/{}/repo/issues?state=all&sort=updated&direction=desc&per_page=1",
                    self.owner
                )
            );
            if let Some(status) = *self.fails.lock().unwrap() {
                return output(false, format!("HTTP/2.0 {status}\r\n\r\n{{}}"));
            }
            let etag = *self.etag.lock().unwrap();
            if arguments.contains(&format!("If-None-Match: {etag}")) {
                return output(false, "HTTP/2.0 304 Not Modified\r\n\r\n".into());
            }
            let limit = *self.rate_limit.lock().unwrap();
            output(
                true,
                format!("HTTP/2.0 200 OK\r\nEtag: {etag}\r\nX-Ratelimit-Limit: {limit}\r\n\r\n[]"),
            )
        }
    }

    #[test]
    fn an_unchanged_sidebar_listing_costs_a_free_probe_until_its_checks_or_age_say_otherwise() {
        let forge = Forge::new();
        let service = GitHubService::new("gh", forge.clone());
        let repository = GitHubRepoKey::new("github.com", None, "sidebar-probe", "repo").unwrap();
        let cancellation = CancellationToken::new();
        let read = |reuse| {
            let listed = match service.sidebar_probe(&repository, reuse, &cancellation) {
                SidebarProbe::Unchanged(listed) => listed,
                SidebarProbe::Read(validator) => service
                    .sidebar_listing(&repository, validator, 50, &[], &cancellation)
                    .unwrap(),
            };
            assert_eq!(listed.pull_requests.len(), 1);
            assert!(listed.read.is_some());
            std::mem::take(&mut *forge.calls.lock().unwrap())
        };

        // Opening a project reads it, and its probe's validator serves next.
        assert_eq!(read(false), ["probe", "listing"]);
        assert_eq!(read(true), ["probe"]);
        assert_eq!(read(false), ["probe", "listing"]);
        // A change GitHub dates.
        *forge.etag.lock().unwrap() = "W/\"2\"";
        assert_eq!(read(true), ["probe", "listing"]);
        assert_eq!(read(true), ["probe"]);
        // Pending checks change without the probe noticing.
        *forge.checks.lock().unwrap() = "PENDING";
        assert_eq!(read(false), ["probe", "listing"]);
        *forge.checks.lock().unwrap() = "SUCCESS";
        assert_eq!(read(true), ["probe", "listing"]);
        assert_eq!(read(true), ["probe"]);
        // An old listing is read again.
        let key = (
            crate::github_status::credential_fingerprint().ok(),
            repository.clone(),
        );
        lock(&LISTINGS).read.get_mut(&key).unwrap().at -= RELIST_AFTER;
        assert_eq!(read(true), ["probe", "listing"]);
        // A probe that fails in passing keeps its validator for the next.
        *forge.fails.lock().unwrap() = Some("502 Bad Gateway");
        assert_eq!(read(true), ["probe", "listing"]);
        *forge.fails.lock().unwrap() = None;
        assert_eq!(read(true), ["probe"]);
        // A repository GitHub refuses to probe is read every time, and asked
        // again only after a while.
        *forge.fails.lock().unwrap() = Some("410 Gone");
        assert_eq!(read(true), ["probe", "listing"]);
        assert_eq!(read(true), ["listing"]);
        *forge.fails.lock().unwrap() = None;
        let refused_at = lock(&LISTINGS).refused.get(&key).copied().unwrap();
        lock(&LISTINGS)
            .refused
            .insert(key.clone(), refused_at - REFUSED_FOR);
        assert_eq!(read(true), ["probe", "listing"]);
        assert_eq!(read(true), ["probe"]);

        // A listing read after the account changed is not kept for the
        // account it started as.
        let other = (Some("another account".to_owned()), repository.clone());
        let validator = SidebarValidator {
            key: other.clone(),
            etag: Some("W/\"3\"".into()),
            answered: true,
        };
        service
            .sidebar_listing(&repository, validator, 50, &[], &cancellation)
            .unwrap();
        assert!(!lock(&LISTINGS).read.contains_key(&other));
    }

    /// GitHub's summary of a replaced check stays failing while its
    /// replacement runs, so listing again on every poll would say no more.
    #[test]
    fn a_running_replacement_of_a_cancelled_check_does_not_list_the_sidebar_again() {
        let forge = Forge::owned_by("sidebar-replaced");
        *forge.checks.lock().unwrap() = "FAILURE";
        let service = GitHubService::new("gh", forge.clone());
        let repository =
            GitHubRepoKey::new("github.com", None, "sidebar-replaced", "repo").unwrap();
        let cancellation = CancellationToken::new();
        let read = |reuse| {
            let listed = match service.sidebar_probe(&repository, reuse, &cancellation) {
                SidebarProbe::Unchanged(listed) => listed,
                SidebarProbe::Read(validator) => service
                    .sidebar_listing(&repository, validator, 50, &[], &cancellation)
                    .unwrap(),
            };
            assert_eq!(
                listed.pull_requests[0].check_outcome(),
                Some(crate::work::CheckOutcome::Pending)
            );
            std::mem::take(&mut *forge.calls.lock().unwrap())
        };
        assert_eq!(read(false), ["probe", "listing", "checks"]);
        assert_eq!(read(true), ["probe"]);
    }

    /// The probe answered within a signed-in account's limit proves gh
    /// signed in; only one that went unanswered, or was answered
    /// anonymously, leaves asking gh, which costs another request of GitHub.
    #[test]
    fn a_relist_asks_whether_gh_is_signed_in_only_when_the_probe_went_unanswered() {
        let forge = Forge::owned_by("sidebar-sign-in");
        let service = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/sidebar-sign-in/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let read = || {
            let read = service.read_repository(
                Path::new("/sidebar-sign-in/checkout"),
                &remotes,
                &[],
                false,
                &cancellation,
            );
            assert!(matches!(
                read.availability,
                GitHubAvailability::Ready { .. }
            ));
            assert_eq!(read.resolved.map(|(_, signed_in)| signed_in), Some(true));
            std::mem::take(&mut *forge.calls.lock().unwrap())
        };
        assert_eq!(read(), ["resolve", "probe", "listing"]);
        // gh sends no token to a host it is not signed in to, and GitHub
        // still answers for a public repository, here one that changed.
        *forge.etag.lock().unwrap() = "W/\"2\"";
        *forge.rate_limit.lock().unwrap() = 60;
        assert_eq!(read(), ["resolve", "probe", "auth", "listing"]);
        *forge.fails.lock().unwrap() = Some("502 Bad Gateway");
        assert_eq!(read(), ["resolve", "probe", "auth", "listing"]);
    }

    /// GitHub answers for a renamed repository under its old name, with
    /// addresses under the new one, so a refresh asks gh for its name again.
    #[test]
    fn a_refresh_follows_a_repository_renamed_since_it_was_resolved() {
        /// GitHub once `sidebar-renamed` moved to `sidebar-moved`.
        struct Renamed(Arc<Forge>);
        impl ProcessExecutor for Renamed {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let old = command.arguments.last().is_some_and(|path| {
                    path.to_string_lossy()
                        .starts_with("repos/sidebar-renamed/repo/issues?")
                });
                if !old {
                    return self.0.execute(command, cancellation);
                }
                self.0.calls.lock().unwrap().push("old probe");
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout:
                        b"HTTP/2.0 200 OK\r\nEtag: W/\"2\"\r\nX-Ratelimit-Limit: 5000\r\n\r\n[]"
                            .to_vec(),
                    stderr: vec![],
                })
            }
        }
        let checkout = Path::new("/sidebar-renamed/checkout");
        let cancellation = CancellationToken::new();
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/sidebar-renamed/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let before = GitHubService::new("gh", Forge::owned_by("sidebar-renamed")).read_repository(
            checkout,
            &remotes,
            &[],
            false,
            &cancellation,
        );
        assert!(matches!(
            before.availability,
            GitHubAvailability::Ready { .. }
        ));

        let forge = Forge::owned_by("sidebar-moved");
        let service = GitHubService::new("gh", Arc::new(Renamed(forge.clone())));
        let refresh = || {
            let read = service.read_repository(checkout, &remotes, &[], true, &cancellation);
            assert!(
                matches!(read.availability, GitHubAvailability::Ready { .. }),
                "{:?}",
                read.availability
            );
            assert_eq!(read.resolved.unwrap().0.owner, "sidebar-moved");
            std::mem::take(&mut *forge.calls.lock().unwrap())
        };
        assert_eq!(
            refresh(),
            ["old probe", "listing", "resolve", "probe", "listing"]
        );
        assert_eq!(refresh(), ["probe"]);
    }

    #[test]
    fn someone_offline_is_not_told_to_sign_in() {
        let forge = Forge::owned_by("sidebar-offline");
        let service = GitHubService::new("gh", forge.clone());
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/sidebar-offline/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        *forge.fails.lock().unwrap() = Some("502 Bad Gateway");
        let read = |error| {
            *forge.sign_in_error.lock().unwrap() = Some(error);
            service
                .read_repository(
                    Path::new("/sidebar-offline/checkout"),
                    &remotes,
                    &[],
                    false,
                    &CancellationToken::new(),
                )
                .availability
        };
        let offline =
            "Get \"https://api.github.com/\": dial tcp 127.0.0.1:9: connect: connection refused";
        let unread = read(offline);
        assert!(unread.is_out_of_reach(), "{unread:?}");
        let gateway = "HTTP 502: Bad Gateway (https://api.github.com/)";
        assert_eq!(
            read(gateway),
            GitHubAvailability::Failed {
                detail: gateway.into()
            }
        );
        assert_eq!(
            read("HTTP 401: Bad credentials (https://api.github.com/)"),
            GitHubAvailability::Unauthenticated
        );
    }

    #[test]
    fn a_checkout_resolves_again_when_its_remotes_or_gh_default_change() {
        let forge = Forge::new();
        let service = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let checkout = Path::new("/sidebar-probe/resolution");
        let origin = crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/sidebar-probe/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        };
        let resolve = |remotes: &[_], reuse| {
            let key = service
                .resolve_repository_cached(checkout, remotes, reuse, &cancellation)
                .unwrap();
            assert_eq!(key.name, "repo");
            std::mem::take(&mut *forge.calls.lock().unwrap()).len()
        };
        let remotes = [origin.clone()];
        assert_eq!(resolve(&remotes, false), 1);
        assert_eq!(resolve(&remotes, true), 0);
        // `gh repo set-default` changes what gh resolves, but no URL.
        let defaulted = [crate::git::RemoteRecord {
            gh_resolved: Some("base".into()),
            ..origin
        }];
        assert_eq!(resolve(&defaulted, true), 1);
        assert_eq!(resolve(&defaulted, true), 0);
        // Opening or retrying the project always resolves.
        assert_eq!(resolve(&defaulted, false), 1);
    }

    #[test]
    fn a_failed_resolution_reuses_the_gh_error_until_it_expires() {
        let forge = Forge::new();
        let service = GitHubService::new("gh", forge.clone());
        let checkout = Path::new("/sidebar-probe/failed-resolution");
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://resolution-cache-test.invalid/owner/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let resolve = || {
            service.resolve_repository_cached(checkout, &remotes, true, &CancellationToken::new())
        };

        let message = "Please authenticate to this GitHub host";
        *forge.resolution_error.lock().unwrap() = Some(message);
        assert_eq!(resolve().unwrap_err().reported_detail(), message);
        *forge.resolution_error.lock().unwrap() = None;
        assert_eq!(resolve().unwrap_err().reported_detail(), message);
        assert_eq!(*forge.calls.lock().unwrap(), ["resolve"]);
        lock(&REPOSITORIES)
            .get_mut(&(checkout.to_path_buf(), false))
            .unwrap()
            .finished -= RESOLUTION_FAILURE_FOR;
        assert_eq!(resolve().unwrap().name, "repo");
        assert_eq!(*forge.calls.lock().unwrap(), ["resolve", "resolve"]);
    }

    #[test]
    fn a_cached_resolution_keeps_the_original_rate_limit_deadline() {
        let forge = Forge::new();
        let service = GitHubService::new("gh", forge.clone());
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://resolution-rate-test.invalid/owner/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let resolve = || {
            service.resolve_repository_cached(
                Path::new("/sidebar-probe/rate-limited-resolution"),
                &remotes,
                true,
                &CancellationToken::new(),
            )
        };
        *forge.resolution_error.lock().unwrap() = Some("secondary rate limit\nRetry-After: 120");
        let Err(GitHubError::RateLimited { limit }) = resolve() else {
            panic!("the failure must hold an absolute deadline");
        };
        assert_eq!(resolve().unwrap_err().rate_limit(), Some(limit));
        assert_eq!(*forge.calls.lock().unwrap(), ["resolve"]);
    }

    #[test]
    fn history_keeps_the_same_page_without_live_check_connections() {
        #[derive(Default)]
        struct Empty(Mutex<Vec<CommandSpec>>);
        impl ProcessExecutor for Empty {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                self.0.lock().unwrap().push(command.clone());
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout:
                        br#"{"data":{"repository":{"open":{"nodes":[]},"history":{"nodes":[]}}}}"#
                            .to_vec(),
                    stderr: vec![],
                })
            }
        }
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let executor = Arc::new(Empty::default());
        let service = GitHubService::new("gh", executor.clone());
        let cancellation = CancellationToken::new();
        let (open, history) = service
            .sidebar_pages(&repository, 50, &cancellation)
            .unwrap();
        assert!(open.is_empty() && history.is_empty());
        let calls = executor.0.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "one request for both pages, with no gh CLI discovery queries"
        );
        let query = calls[0]
            .arguments
            .iter()
            .find_map(|arg| arg.to_str().and_then(|s| s.strip_prefix("query=")))
            .unwrap()
            .to_owned();
        assert!(query.contains("rateLimit{cost}"));
        let (open, history) = query.split_once(" history:").unwrap();
        assert!(history.contains("field:CREATED_AT,direction:DESC"));
        assert!(!history.contains("states:OPEN"));
        for cheap_size in ["additions", "deletions", "changedFiles"] {
            assert!(history.contains(cheap_size));
        }
        for expensive in [
            "statusCheckRollup",
            "mergeable",
            "mergeStateStatus",
            "labels",
        ] {
            assert!(!history.contains(expensive));
        }
        assert!(open.contains("states:OPEN"));
        assert!(open.contains("statusCheckRollup{state}"));
        assert!(!open.contains("contexts("));
    }

    #[test]
    fn history_never_erases_live_check_state() {
        let repository = GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap();
        let live = parse_pull_request(br#"{"number":7,"title":"Live","state":"OPEN","headRefName":"feature","baseRefName":"main","updatedAt":"now","url":"https://github.com/owner/repo/pull/7","statusCheckRollup":[{"__typename":"StatusContext","context":"ci","state":"FAILURE"}]}"#, &repository).unwrap();
        let history = parse_pull_request(br#"{"number":7,"title":"History","state":"OPEN","headRefName":"feature","baseRefName":"main","updatedAt":"now","url":"https://github.com/owner/repo/pull/7"}"#, &repository).unwrap();
        let closed = parse_pull_request(br#"{"number":8,"title":"Closed","state":"MERGED","headRefName":"old","baseRefName":"main","updatedAt":"now","url":"https://github.com/owner/repo/pull/8"}"#, &repository).unwrap();
        let mut rows = vec![live.clone()];
        append_recent_history(&mut rows, vec![history, closed.clone()]);
        assert_eq!(rows, vec![live, closed]);
        assert!(!rows[0].check_summaries().is_empty());
    }

    #[test]
    fn cross_process_repo_resolution_cache_avoids_duplicate_gh_calls() {
        let dir = tempfile::tempdir().unwrap();
        let previous = polling::set_test_shared_root(Some(dir.path().join("gh-cache")));
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                polling::set_test_shared_root(self.0.take());
            }
        }
        let _restore = Restore(previous);

        let forge = Forge::new();
        let service = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let checkout = Path::new("/shared-cache/checkout");
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/shared-cache/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];

        // First process resolves via `gh repo view` and writes to the shared cache.
        let resolved = service
            .resolve_repository_cached(checkout, &remotes, true, &cancellation)
            .unwrap();
        assert_eq!(resolved.name, "repo");
        assert_eq!(
            std::mem::take(&mut *forge.calls.lock().unwrap()),
            ["resolve"]
        );

        // Simulate a cold second process (such as cagentsd or another window) by
        // dropping the in-memory cache entry.
        lock(&REPOSITORIES).remove(&(checkout.to_path_buf(), false));

        // Second process hits the shared disk cache with zero `gh` calls.
        let cached = service
            .resolve_repository_cached(checkout, &remotes, true, &cancellation)
            .unwrap();
        assert_eq!(cached, resolved);
        assert!(forge.calls.lock().unwrap().is_empty());

        // Changing remotes invalidates the fingerprint and re-resolves via `gh`.
        let updated_remotes = [crate::git::RemoteRecord {
            gh_resolved: Some("base".into()),
            ..remotes[0].clone()
        }];
        let re_resolved = service
            .resolve_repository_cached(checkout, &updated_remotes, true, &cancellation)
            .unwrap();
        assert_eq!(re_resolved.name, "repo");
        assert_eq!(
            std::mem::take(&mut *forge.calls.lock().unwrap()),
            ["resolve"]
        );
    }

    /// GitHub dates no change when a pull request that passed comes to wait
    /// for a required check, which its page shows once it lists them again.
    #[test]
    fn an_unchanged_listing_shows_what_its_checks_come_to_since() {
        use crate::work::CheckOutcome;
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                polling::set_test_shared_root(self.0.take());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-cache");
        let _restore = Restore(polling::set_test_shared_root(Some(root.clone())));

        let forge = Forge::owned_by("kept-listing");
        *forge.checks.lock().unwrap() = "FAILURE";
        *forge.rerun.lock().unwrap() = Some("CLEAN");
        let service = GitHubService::new("gh", forge.clone());
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/kept-listing/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let read = |revalidate| {
            let read = service.read_repository(
                Path::new("/kept-listing/checkout"),
                &remotes,
                &["b"],
                revalidate,
                &CancellationToken::new(),
            );
            let GitHubAvailability::Ready { pull_requests, .. } = read.availability else {
                panic!("{:?}", read.availability);
            };
            let calls = std::mem::take(&mut *forge.calls.lock().unwrap());
            (pull_requests[0].0.check_outcome().unwrap(), calls)
        };
        assert_eq!(
            read(false),
            (
                CheckOutcome::Passing,
                vec!["resolve", "probe", "listing", "checks"]
            )
        );
        *forge.rerun.lock().unwrap() = Some("BLOCKED");
        // Only just listed, they aren't asked for again yet.
        assert_eq!(read(true), (CheckOutcome::Passing, vec!["probe"]));
        let path = root.join("numbered-items.json");
        let mut cache: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for entry in cache["entries"].as_object_mut().unwrap().values_mut() {
            entry["recorded_at"] = (polling::now() - 150).into();
        }
        std::fs::write(&path, cache.to_string()).unwrap();
        assert_eq!(read(true), (CheckOutcome::Pending, vec!["probe", "checks"]));
        assert_eq!(read(true), (CheckOutcome::Pending, vec!["probe"]));
    }

    /// GitHub blocks a pull request while a required check runs again, and
    /// dates no change. Once its page has shown the check as pending, the
    /// sidebar doesn't keep showing that it passed.
    #[test]
    fn an_unchanged_listing_is_read_again_once_a_page_shows_its_checks_running() {
        use crate::work::CheckOutcome;
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                polling::set_test_shared_root(self.0.take());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let _restore = Restore(polling::set_test_shared_root(Some(
            dir.path().join("gh-cache"),
        )));

        let forge = Forge::owned_by("rerun-listing");
        let service = GitHubService::new("gh", forge.clone());
        let repository = GitHubRepoKey::new("github.com", None, "rerun-listing", "repo").unwrap();
        let cancellation = CancellationToken::new();
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/rerun-listing/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let read = |revalidate| {
            let read = service.read_repository(
                Path::new("/rerun-listing/checkout"),
                &remotes,
                &["b"],
                revalidate,
                &cancellation,
            );
            let GitHubAvailability::Ready { pull_requests, .. } = read.availability else {
                panic!("{:?}", read.availability);
            };
            let calls = std::mem::take(&mut *forge.calls.lock().unwrap());
            (pull_requests[0].0.clone(), calls)
        };
        let (listed, calls) = read(false);
        assert_eq!(calls, ["resolve", "probe", "listing"]);
        assert_eq!(listed.check_outcome(), Some(CheckOutcome::Passing));
        assert_eq!(read(true).1, ["probe"]);

        *forge.checks.lock().unwrap() = "PENDING";
        let mut paged = listed;
        paged.status_check_rollup = Some(
            serde_json::from_value(serde_json::json!([
                {"__typename": "StatusContext", "context": "All checks", "state": "PENDING"},
            ]))
            .unwrap(),
        );
        // Asked for in a later second than the listing was.
        crate::github::record_discovered_pull_requests(
            &repository,
            [&paged],
            polling::now() + 1,
            &cancellation,
        );
        let (listed, calls) = read(true);
        assert_eq!(calls, ["probe", "listing"]);
        assert_eq!(listed.check_outcome(), Some(CheckOutcome::Pending));
    }

    #[test]
    fn cross_process_sidebar_listing_cache_revalidates_with_304_without_graphql() {
        let dir = tempfile::tempdir().unwrap();
        let previous = polling::set_test_shared_root(Some(dir.path().join("gh-cache")));
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                polling::set_test_shared_root(self.0.take());
            }
        }
        let _restore = Restore(previous);

        let forge = Forge::owned_by("shared-listing");
        let service = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let checkout = Path::new("/shared-listing/checkout");
        let remotes = [crate::git::RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/shared-listing/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];

        // First window fetches resolution, probe, and GraphQL listing.
        let first = service.read_repository(checkout, &remotes, &[], false, &cancellation);
        assert!(matches!(
            first.availability,
            GitHubAvailability::Ready { .. }
        ));
        assert_eq!(
            std::mem::take(&mut *forge.calls.lock().unwrap()),
            ["resolve", "probe", "listing"]
        );

        // Simulate a cold second window by clearing both in-memory caches.
        lock(&REPOSITORIES).remove(&(checkout.to_path_buf(), false));
        let repo_key = first.resolved.unwrap().0;
        let cred = crate::github_status::credential_fingerprint().ok();
        lock(&LISTINGS).read.remove(&(cred, repo_key));

        // Second window reuses cached resolution and revalidates via free 304
        // Not Modified probe — zero GraphQL `resolve` or `listing` calls!
        let second = service.read_repository(checkout, &remotes, &[], true, &cancellation);
        assert!(matches!(
            second.availability,
            GitHubAvailability::Ready { .. }
        ));
        assert_eq!(std::mem::take(&mut *forge.calls.lock().unwrap()), ["probe"]);
    }
}
