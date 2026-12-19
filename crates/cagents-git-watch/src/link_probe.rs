//! Bounded asynchronous link probes for unresolved linked-worktree administration entries.

use super::*;

pub(super) const FIRST_LINK_CHECK: Duration = Duration::from_secs(2);
pub(super) const MAX_LINK_CHECK_INTERVAL: Duration = Duration::from_secs(60);
pub(super) const LINK_PROBE_TIMEOUT: Duration = Duration::from_millis(500);
pub(super) const MAX_LINK_PROBES: usize = 4;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LinkProbe {
    pub(super) path: PathBuf,
    pub(super) identity: (u64, u64),
}

pub(super) type LinkProbeAnswer = mpsc::Receiver<bool>;

// A stat blocked on a mount can outlive both its deadline and its monitor.
// Keep its permit until it returns. A replaced link has its own identity.
#[derive(Clone, Default)]
pub(super) struct LinkProbeRegistry(pub(super) Arc<Mutex<BTreeMap<LinkProbe, ProjectId>>>);

pub(super) struct LinkProbePermit {
    pub(super) registry: LinkProbeRegistry,
    pub(super) probe: LinkProbe,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum LinkProbeUnavailable {
    InFlight,
    Deferred,
}

impl Drop for LinkProbePermit {
    fn drop(&mut self) {
        self.registry
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.probe);
    }
}

impl LinkProbeRegistry {
    pub(super) fn acquire(
        &self,
        project: ProjectId,
        probe: LinkProbe,
    ) -> Result<LinkProbePermit, LinkProbeUnavailable> {
        let mut active = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if active.contains_key(&probe) {
            return Err(LinkProbeUnavailable::InFlight);
        }
        if active.len() >= MAX_LINK_PROBES || active.values().any(|owner| *owner == project) {
            return Err(LinkProbeUnavailable::Deferred);
        }
        active.insert(probe.clone(), project);
        Ok(LinkProbePermit {
            registry: self.clone(),
            probe,
        })
    }

    pub(super) fn start(
        &self,
        project: ProjectId,
        path: &Path,
        identity: (u64, u64),
        is_directory: impl FnOnce(&Path) -> bool + Send + 'static,
    ) -> Result<LinkProbeAnswer, LinkProbeUnavailable> {
        let permit = self.acquire(
            project,
            LinkProbe {
                path: path.to_owned(),
                identity,
            },
        )?;
        let (answer, result) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("git-link-probe".into())
            .spawn(move || {
                let available = is_directory(&permit.probe.path);
                let _ = answer.send(available);
                drop(permit);
            })
            .map_err(|_| LinkProbeUnavailable::Deferred)?;
        Ok(result)
    }
}

pub(super) struct LinkCheck {
    pub(super) identity: (u64, u64),
    pub(super) deadline: Instant,
    pub(super) interval: Duration,
    pub(super) answer: Option<LinkProbeAnswer>,
}

/// An unresolved administrative link has no directory to watch. Check just
/// its target on a timer until native events can take over.
#[derive(Default)]
pub(super) struct LinkChecks(BTreeMap<(ProjectId, PathBuf), LinkCheck>);

impl LinkChecks {
    pub(super) fn configure(&mut self, projects: &BTreeMap<ProjectId, Arc<Project>>, now: Instant) {
        let mut previous = std::mem::take(&mut self.0);
        for (&project, plan) in projects {
            let Some(administration) = &plan.administration else {
                continue;
            };
            for (path, &identity) in &administration.unresolved_links {
                let key = (project, path.clone());
                let check = previous
                    .remove(&key)
                    .filter(|check| check.identity == identity)
                    .unwrap_or(LinkCheck {
                        identity,
                        deadline: now + FIRST_LINK_CHECK,
                        interval: FIRST_LINK_CHECK,
                        answer: None,
                    });
                self.0.insert(key, check);
            }
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.0.values().map(|check| check.deadline).min()
    }

    pub(super) fn check_due(
        &mut self,
        clock: impl Fn() -> Instant,
        mut start_probe: impl FnMut(
            ProjectId,
            &Path,
            (u64, u64),
        ) -> Result<LinkProbeAnswer, LinkProbeUnavailable>,
    ) -> BTreeSet<ProjectId> {
        let now = clock();
        let mut ready = BTreeSet::new();
        for ((project, path), check) in &mut self.0 {
            if check.deadline > now {
                continue;
            }
            let available = if let Some(answer) = check.answer.take() {
                answer.try_recv().unwrap_or(false)
            } else {
                match start_probe(*project, path, check.identity) {
                    Ok(answer) => {
                        check.answer = Some(answer);
                        check.deadline = clock() + LINK_PROBE_TIMEOUT;
                        continue;
                    }
                    Err(LinkProbeUnavailable::Deferred) => {
                        // Capacity says nothing about whether this target is broken.
                        check.deadline = clock() + check.interval;
                        continue;
                    }
                    Err(LinkProbeUnavailable::InFlight) => false,
                }
            };
            if available {
                ready.insert(*project);
                // Give the owner time to install the next plan. Retry if
                // the scan raced another outage or could not finish.
                check.interval = MAX_LINK_CHECK_INTERVAL;
            } else {
                check.interval = (check.interval * 2).min(MAX_LINK_CHECK_INTERVAL);
            }
            check.deadline = clock() + check.interval;
        }
        ready
    }
}
