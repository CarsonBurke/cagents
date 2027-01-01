//! Estimates how long each provider keeps a conversation's prompt cache.
//!
//! Claude says with each request how long the cache it wrote lasts, so its
//! estimate rests on that. Other providers keep a cache for a time they only
//! document, and loosely: there the documented lifetime is where an estimate
//! starts. Each conversation's runtime measures whether its cache survived
//! the long idle gaps it saw (see [`crate::chat::prompt_cache`]); the daemon
//! collects those observations per provider account whenever it lists
//! sessions, keeps them across restarts, and settles on the lifetime they
//! contradict least.
use crate::account::AccountId;
use crate::agent::Provider;
use crate::agent_execution::directory::{PromptCache, SessionAccount, TtlBasis};
use crate::chat::prompt_cache::{Activity, Observation};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

const MINUTE_MS: u64 = 60 * 1000;
const FILE_NAME: &str = "prompt-cache.json";
const VERSION: u32 = 3;
const MAX_BYTES: u64 = 1024 * 1024;
/// Observations kept per account, newest last.
const KEPT: usize = 64;
/// Accounts kept, most recently observed last.
const ACCOUNTS: usize = 32;
/// The shortest gap a runtime measures; below it nothing is known.
const SHORTEST_MEASURED_MS: u64 = 2 * MINUTE_MS;
/// How many more observations a lifetime other than the documented one must
/// explain: one hit or miss may come from something other than time, such as
/// a changed system prompt or model.
const DOCUMENTED_WEIGHT: usize = 1;

/// How long OpenAI documents keeping what a request to `model` cached, where
/// that rests on the model alone: at least 30 minutes from GPT-5.6 on, unless
/// a request asks for 12 hours, which Codex doesn't by default, and typically
/// around 30 for GPT-5.5, which has no shorter retention. Models before those
/// keep it for 5 to 10 minutes or around 30, as the organization's data
/// retention has it, which nothing here tells.
/// See "Cache lifetime" in OpenAI's prompt caching guide.
fn codex_ttl(model: &str) -> Option<u64> {
    let version = model.strip_prefix("gpt-")?.split('-').next()?;
    let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
    let version: (u32, u32) = (major.parse().ok()?, minor.parse().ok()?);
    (version >= (5, 5)).then_some(30 * MINUTE_MS)
}

/// The lifetime `observations` contradict least, starting from `assumed`.
///
/// A hit after a gap says the cache lasts at least that long, and a miss
/// says it lasts less. Each candidate lifetime counts the observations it
/// contradicts, and one other than `assumed` counts [`DOCUMENTED_WEIGHT`]
/// more. Ties go to the documented lifetime, then to the shorter one, so an
/// estimate never calls a cache warm on less evidence than it has.
fn estimate(assumed: Option<u64>, observations: &[Observation]) -> Option<(u64, TtlBasis)> {
    if observations.is_empty() {
        return assumed.map(|assumed| (assumed, TtlBasis::Assumed));
    }
    let contradicted = |ttl: u64| {
        observations
            .iter()
            .filter(|observation| (observation.gap_ms <= ttl) != observation.hit)
            .count()
    };
    let observed = observations
        .iter()
        .filter(|observation| observation.hit)
        .map(|observation| observation.gap_ms)
        .chain([SHORTEST_MEASURED_MS])
        .filter(|ttl| Some(*ttl) != assumed)
        .map(|ttl| (contradicted(ttl) + DOCUMENTED_WEIGHT, ttl))
        .min();
    match (assumed, observed) {
        (Some(assumed), Some((cost, _))) if contradicted(assumed) <= cost => {
            Some((assumed, TtlBasis::Assumed))
        }
        (_, Some((_, ttl))) => Some((ttl, TtlBasis::Observed)),
        (Some(assumed), None) => Some((assumed, TtlBasis::Assumed)),
        (None, None) => None,
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Document {
    version: u32,
    accounts: Vec<Account>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Account {
    /// The provider's executable name, which stays stable as providers are
    /// added, unlike its wire encoding.
    provider: String,
    account: AccountId,
    observations: Vec<Observation>,
}

#[derive(Default)]
struct Accounts {
    accounts: Vec<Account>,
    /// Until the first successful read, these observations are provisional.
    loaded: bool,
    /// Something was learned that the file doesn't hold yet.
    unsaved: bool,
}

impl Accounts {
    fn load(&mut self, path: Option<&Path>) -> io::Result<()> {
        if self.loaded {
            return Ok(());
        }
        let document = path.map(read_document).transpose()?.flatten();
        let saved = document.map_or_else(Vec::new, |document| document.accounts);
        let pending = std::mem::replace(&mut self.accounts, saved);
        self.loaded = true;
        self.unsaved = false;
        for account in pending {
            self.record(&account.provider, &account.account, account.observations);
        }
        // Match pending observations against the full saved history before
        // evicting accounts, so an old replay cannot make an account new.
        self.trim_accounts();
        Ok(())
    }

    fn trim_accounts(&mut self) {
        // Until we can compare against the saved document, up to ACCOUNTS
        // provisional entries may turn out to be replays that teach nothing.
        let limit = if self.loaded { ACCOUNTS } else { 2 * ACCOUNTS };
        let excess = self.accounts.len().saturating_sub(limit);
        self.accounts.drain(..excess);
    }

    fn record(
        &mut self,
        provider: &str,
        account: &AccountId,
        observations: Vec<Observation>,
    ) -> &[Observation] {
        let accounts = &mut self.accounts;
        let index = accounts
            .iter()
            .position(|known| known.provider == provider && &known.account == account);
        let mut known = match index {
            Some(index) => accounts.remove(index),
            None => Account {
                provider: provider.to_owned(),
                account: account.clone(),
                observations: Vec::new(),
            },
        };
        let before = known.observations.clone();
        known.observations.extend(
            observations
                .into_iter()
                .filter(|observation| !before.contains(observation)),
        );
        known.observations.sort_by_key(|observation| observation.at);
        let excess = known.observations.len().saturating_sub(KEPT);
        known.observations.drain(..excess);
        // An observation already dropped as old comes back with every listing
        // while its conversation runs; it teaches nothing.
        let learned = known.observations != before;
        self.unsaved |= learned;
        match index {
            Some(index) if !learned => {
                accounts.insert(index, known);
                &accounts[index].observations
            }
            None if known.observations.is_empty() => &[],
            _ => {
                // Most recently observed last, so the oldest is dropped first.
                let index = accounts.len();
                accounts.push(known);
                &accounts[index].observations
            }
        }
    }
}

/// Every account's observations, and where they are kept.
pub(in crate::host) struct Calibration {
    /// Absent for a daemon that keeps them in memory only, as tests do.
    path: Option<PathBuf>,
    accounts: Mutex<Accounts>,
    /// Held while saving, so saves land in the order they were taken.
    saving: Mutex<()>,
}

impl Calibration {
    /// The running installation's calibration, kept in its cache directory.
    pub(in crate::host) fn installation() -> Self {
        Self::kept_at(crate::instance::project_dirs().map(|dirs| dirs.cache_dir().join(FILE_NAME)))
    }

    fn kept_at(path: Option<PathBuf>) -> Self {
        Self {
            path,
            accounts: Mutex::default(),
            saving: Mutex::new(()),
        }
    }

    pub(in crate::host) fn in_memory() -> Self {
        Self::kept_at(None)
    }

    /// Estimates the conversation's cache from what `activity` reports and,
    /// where its provider doesn't say how long a cache lasts, from what is
    /// known about its account, which first learns what `activity` observed.
    /// `None` when no request was observed, or nothing says how long the
    /// provider keeps a cache. A Codex conversation says so by `model`, which
    /// it runs on; one on a model without a documented lifetime neither
    /// learns from its account's others, which last another time, nor teaches
    /// them. Call [`Self::save`] once done estimating.
    pub(in crate::host) fn estimate(
        &self,
        provider: Provider,
        model: Option<&str>,
        account: Option<&SessionAccount>,
        activity: Activity,
        context_tokens: u64,
    ) -> Option<PromptCache> {
        let requested_at = activity.requested_at?;
        let assumed = match provider {
            Provider::Codex => model.and_then(codex_ttl),
            Provider::Claude
            | Provider::Omp
            | Provider::Antigravity
            | Provider::Muse
            | Provider::OpenCode
            | Provider::Vibe => None,
        };
        let (ttl_ms, basis) = match (activity.ttl_ms, provider) {
            (Some(ttl_ms), _) => (ttl_ms, TtlBasis::Reported),
            // Claude reports how long each cache write lasts; what it hasn't
            // reported, such as for a prompt too short to cache, is unknown.
            (None, Provider::Claude) => return None,
            (None, Provider::Codex) if assumed.is_none() => return None,
            (None, _) => match account {
                Some(account) => {
                    self.calibrate(provider, assumed, account, activity.observations)?
                }
                // Observations filed under no account would mix accounts.
                None => estimate(assumed, &[])?,
            },
        };
        Some(PromptCache {
            requested_at,
            ttl_ms,
            basis,
            context_tokens,
        })
    }

    fn calibrate(
        &self,
        provider: Provider,
        assumed: Option<u64>,
        account: &SessionAccount,
        observations: Vec<Observation>,
    ) -> Option<(u64, TtlBasis)> {
        let mut state = self.accounts.lock().unwrap_or_else(|p| p.into_inner());
        let _ = state.load(self.path.as_deref());
        let observations = state.record(provider.executable(), &account.id, observations);
        let estimated = estimate(assumed, observations);
        state.trim_accounts();
        estimated
    }

    /// Writes what was learned since the last save to the calibration file.
    pub(in crate::host) fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let _saving = self.saving.lock().unwrap_or_else(|p| p.into_inner());
        let document = {
            let mut state = self.accounts.lock().unwrap_or_else(|p| p.into_inner());
            if !state.unsaved {
                return;
            }
            if let Err(error) = state.load(Some(path)) {
                tracing::warn!(%error, "prompt cache observations could not be loaded before saving");
                return;
            }
            if !std::mem::take(&mut state.unsaved) {
                return;
            }
            Document {
                version: VERSION,
                accounts: state.accounts.clone(),
            }
        };
        if let Err(error) = write_document(path, &document) {
            tracing::warn!(%error, "prompt cache observations were not saved");
            // The next listing tries again.
            self.accounts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .unsaved = true;
        }
    }
}

fn read_document(path: &Path) -> io::Result<Option<Document>> {
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the calibration path is not a regular file",
        ));
    }
    if metadata.len() > MAX_BYTES {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Document>(&bytes)
        .ok()
        .filter(|document| document.version == VERSION))
}

fn write_document(path: &Path, document: &Document) -> std::io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the calibration file has no directory"))?;
    crate::secure_file::prepare_private_directory(directory)?;
    let bytes = serde_json::to_vec(document).map_err(std::io::Error::other)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".prompt-cache.")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
        .tempfile_in(directory)?;
    // Reconstructible prompt-cache TTL calibration cache in `cache_dir()`;
    // atomic rename prevents torn reads without paying an fsync per sample.
    temporary.write_all(&bytes)?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One OpenAI documents a lifetime for.
    const MODEL: Option<&str> = Some("gpt-5.6-luna");

    fn observation(at: u64, gap_minutes: u64, hit: bool) -> Observation {
        Observation {
            at,
            gap_ms: gap_minutes * MINUTE_MS,
            hit,
        }
    }

    fn account() -> SessionAccount {
        SessionAccount {
            id: "codex/system".parse().unwrap(),
            label: None,
            status: None,
            remaining: Vec::new(),
            stale: false,
            observed_at: None,
            ordinary_usage_allowed: None,
        }
    }

    fn requested(observations: Vec<Observation>) -> Activity {
        Activity {
            requested_at: Some(1),
            observations,
            ttl_ms: None,
        }
    }

    #[test]
    fn the_documented_ttl_holds_until_observations_contradict_it() {
        let five = Some(5 * MINUTE_MS);
        let assumed = Some((5 * MINUTE_MS, TtlBasis::Assumed));
        assert_eq!(estimate(five, &[]), assumed);
        // Hits within it, and a single hit or miss against it, change nothing.
        assert_eq!(
            estimate(five, &[observation(1, 3, true), observation(2, 4, false)]),
            assumed
        );
        assert_eq!(estimate(five, &[observation(1, 9, true)]), assumed);
        // Repeated hits after longer gaps prove the cache lasts longer, as
        // far as the shortest of them that most observations agree with.
        assert_eq!(
            estimate(
                five,
                &[
                    observation(1, 9, true),
                    observation(2, 12, true),
                    observation(3, 30, false),
                ]
            ),
            Some((12 * MINUTE_MS, TtlBasis::Observed))
        );
        // Repeated misses within it lower it to what is known to survive.
        assert_eq!(
            estimate(
                five,
                &[
                    observation(1, 3, true),
                    observation(2, 4, false),
                    observation(3, 4, false),
                ]
            ),
            Some((3 * MINUTE_MS, TtlBasis::Observed))
        );
    }

    #[test]
    fn one_lucky_hit_does_not_outweigh_the_misses_around_it() {
        let five = Some(5 * MINUTE_MS);
        let mut observations = vec![observation(1, 9, true)];
        observations.extend((2..6).map(|at| observation(at, 6 + at % 3, false)));
        assert_eq!(
            estimate(five, &observations),
            Some((5 * MINUTE_MS, TtlBasis::Assumed))
        );
    }

    #[test]
    fn a_provider_without_a_documented_ttl_is_unknown_until_observed() {
        assert_eq!(estimate(None, &[]), None);
        assert_eq!(
            estimate(None, &[observation(1, 12, true)]),
            Some((12 * MINUTE_MS, TtlBasis::Observed))
        );
        assert_eq!(
            estimate(None, &[observation(1, 3, false), observation(2, 9, false)]),
            Some((SHORTEST_MEASURED_MS, TtlBasis::Observed))
        );
    }

    #[test]
    fn codex_keeps_a_cache_as_long_as_its_model_is_documented_to() {
        let half_hour = Some(30 * MINUTE_MS);
        for (model, ttl) in [
            ("gpt-5.5", half_hour),
            ("gpt-5.5-pro", half_hour),
            ("gpt-5.6-luna", half_hour),
            ("gpt-5.10", half_hour),
            ("gpt-6-sol", half_hour),
            ("gpt-6.2-sol", half_hour),
            // The organization's data retention decides.
            ("gpt-5.4", None),
            ("gpt-5.1-codex-max", None),
            ("gpt-5-codex", None),
            ("gpt-4.1", None),
            // Not OpenAI's numbering, so nothing is known of it.
            ("gpt-oss-120b", None),
            ("o4-mini", None),
            ("local-model", None),
            ("", None),
        ] {
            assert_eq!(codex_ttl(model), ttl, "{model}");
        }
    }

    /// What an account's conversations on documented models showed says
    /// nothing of one on another model, nor the other way round.
    #[test]
    fn a_codex_model_without_a_documented_lifetime_is_unknown() {
        let calibration = Calibration::in_memory();
        let account = account();
        let estimate = |model, observations| {
            calibration
                .estimate(
                    Provider::Codex,
                    model,
                    Some(&account),
                    requested(observations),
                    0,
                )
                .map(|cache| (cache.ttl_ms, cache.basis))
        };
        let misses = vec![observation(1, 9, false), observation(2, 10, false)];
        for model in [Some("gpt-5.4"), None] {
            assert_eq!(estimate(model, misses.clone()), None);
        }
        assert_eq!(
            estimate(MODEL, Vec::new()),
            Some((30 * MINUTE_MS, TtlBasis::Assumed))
        );
        let longer = vec![observation(3, 40, true), observation(4, 50, true)];
        assert_eq!(
            estimate(MODEL, longer),
            Some((50 * MINUTE_MS, TtlBasis::Observed))
        );
        assert_eq!(estimate(Some("gpt-5.4"), Vec::new()), None);
    }

    #[test]
    fn a_reported_lifetime_is_taken_as_reported() {
        let calibration = Calibration::in_memory();
        let estimated = calibration
            .estimate(
                Provider::Claude,
                None,
                None,
                Activity {
                    requested_at: Some(7),
                    // Whatever was observed, the provider said.
                    observations: vec![observation(1, 3, false), observation(2, 4, false)],
                    ttl_ms: Some(60 * MINUTE_MS),
                },
                120_000,
            )
            .unwrap();
        assert_eq!(
            estimated,
            PromptCache {
                requested_at: 7,
                ttl_ms: 60 * MINUTE_MS,
                basis: TtlBasis::Reported,
                context_tokens: 120_000,
            }
        );
        assert_eq!(
            calibration.estimate(Provider::Claude, None, None, requested(Vec::new()), 0),
            None,
            "Claude has not said how long its cache lasts"
        );
        assert_eq!(
            calibration.estimate(Provider::Codex, MODEL, None, Activity::default(), 0),
            None,
            "no request was observed"
        );
        assert_eq!(
            calibration.estimate(Provider::Omp, None, None, requested(Vec::new()), 0),
            None,
            "nothing says how long the cache lasts"
        );
    }

    #[test]
    fn a_failed_first_read_does_not_replace_recovered_observations() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let backup = directory.path().join("saved.json");
        let account = account();
        let old = observation(100, 9, true);
        let new = observation(200, 12, true);
        let saved = Calibration::kept_at(Some(backup.clone()));
        saved.estimate(
            Provider::Codex,
            MODEL,
            Some(&account),
            requested(vec![old]),
            0,
        );
        saved.save();

        std::fs::create_dir(&path).unwrap();
        let calibration = Calibration::kept_at(Some(path.clone()));
        calibration.estimate(
            Provider::Codex,
            MODEL,
            Some(&account),
            requested(vec![new]),
            0,
        );
        calibration.save();

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(backup, &path).unwrap();
        calibration.save();

        let document = read_document(&path).unwrap().unwrap();
        assert_eq!(document.accounts[0].observations, [old, new]);
    }

    #[test]
    fn replays_from_every_saved_account_do_not_evict_a_new_observation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let old = observation(100, 9, true);
        let replayed = observation(200, 12, true);
        let saved = Document {
            version: VERSION,
            accounts: (0..ACCOUNTS)
                .map(|index| Account {
                    provider: "codex".into(),
                    account: format!("codex/{}", uuid::Uuid::from_u128(index as u128))
                        .parse()
                        .unwrap(),
                    observations: vec![old, replayed],
                })
                .collect(),
        };
        std::fs::create_dir(&path).unwrap();
        let calibration = Calibration::kept_at(Some(path.clone()));
        let newcomer = account();
        let new_observation = observation(300, 15, true);
        calibration.estimate(
            Provider::Codex,
            MODEL,
            Some(&newcomer),
            requested(vec![new_observation]),
            0,
        );
        for saved_account in &saved.accounts {
            let replay_account = SessionAccount {
                id: saved_account.account.clone(),
                ..account()
            };
            calibration.estimate(
                Provider::Codex,
                MODEL,
                Some(&replay_account),
                requested(vec![replayed]),
                0,
            );
        }

        std::fs::remove_dir(&path).unwrap();
        write_document(&path, &saved).unwrap();
        calibration.save();

        let recovered = read_document(&path).unwrap().unwrap();
        let mut expected = saved.accounts;
        expected.remove(0);
        expected.push(Account {
            provider: "codex".into(),
            account: newcomer.id,
            observations: vec![new_observation],
        });
        assert_eq!(recovered.accounts, expected);
    }

    #[test]
    fn observations_are_collected_once_and_kept_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cache").join(FILE_NAME);
        let activity = requested(vec![observation(100, 40, true), observation(200, 50, true)]);
        let calibration = Calibration::kept_at(Some(path.clone()));
        let estimated = calibration
            .estimate(
                Provider::Codex,
                MODEL,
                Some(&account()),
                activity.clone(),
                120_000,
            )
            .unwrap();
        assert_eq!(
            (estimated.ttl_ms, estimated.basis),
            (50 * MINUTE_MS, TtlBasis::Observed)
        );
        assert!(!path.exists(), "saved only once asked");
        calibration.save();
        let saved = std::fs::metadata(&path).unwrap().modified().unwrap();
        // Listing again collects nothing new, so nothing is written.
        calibration.estimate(Provider::Codex, MODEL, Some(&account()), activity, 120_000);
        calibration.save();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), saved);

        let restarted = Calibration::kept_at(Some(path.clone()));
        let estimated = restarted
            .estimate(
                Provider::Codex,
                MODEL,
                Some(&account()),
                requested(Vec::new()),
                1_000,
            )
            .unwrap();
        assert_eq!(estimated.ttl_ms, 50 * MINUTE_MS);
        let saved = read_document(&path).unwrap().unwrap();
        assert_eq!(saved.accounts.len(), 1);
        assert_eq!(saved.accounts[0].observations.len(), 2);
    }

    #[test]
    fn each_account_is_calibrated_on_its_own() {
        let calibration = Calibration::in_memory();
        let observed = requested(vec![observation(1, 40, true), observation(2, 50, true)]);
        let longer = calibration
            .estimate(Provider::Codex, MODEL, Some(&account()), observed, 0)
            .unwrap();
        assert_eq!(longer.ttl_ms, 50 * MINUTE_MS);
        let other = calibration
            .estimate(Provider::Codex, MODEL, None, requested(Vec::new()), 0)
            .unwrap();
        assert_eq!(
            (other.ttl_ms, other.basis),
            (30 * MINUTE_MS, TtlBasis::Assumed)
        );
    }

    #[test]
    fn an_observation_dropped_as_old_is_not_learned_again() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE_NAME);
        let calibration = Calibration::kept_at(Some(path.clone()));
        let newer = requested(
            (0..KEPT as u64)
                .map(|at| observation(1_000 + at, 3, true))
                .collect(),
        );
        calibration.estimate(Provider::Codex, MODEL, Some(&account()), newer, 0);
        calibration.save();
        std::fs::remove_file(&path).unwrap();
        let old = requested(vec![observation(5, 3, true)]);
        calibration.estimate(Provider::Codex, MODEL, Some(&account()), old, 0);
        calibration.save();
        assert!(!path.exists(), "nothing changed, so nothing was written");
    }
}
