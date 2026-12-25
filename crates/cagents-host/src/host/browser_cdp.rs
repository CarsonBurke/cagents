//! Lets agents drive the browser panes they control over the Chrome
//! DevTools Protocol, through a loopback endpoint the daemon serves.
//! See `docs/agent-execution.md#browser-panes`.
//!
//! A window hands the daemon its browser's DevTools relay
//! ([`crate::browser_agent::Request::Relay`]); an agent's CDP client
//! connects to a URL `cagents browser endpoint` mints. The [`hub`] between
//! them decides what each agent sees and may send.

mod connection;
mod endpoint;
mod hub;
mod policy;
mod relay;
mod service;

use std::{
    collections::{HashMap, HashSet},
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, MutexGuard, Weak, mpsc},
    thread,
    time::{Duration, Instant},
};

pub(in crate::host) use endpoint::Grant;
use hub::{ClientKey, Hub, NOW_SANDBOXED, SESSION_ENDED, Work};
use service::Service;

use super::state::{HostLock, SharedHost};
use crate::{
    agent_execution::{Authority, Lineage},
    browser_agent::{BrowserAgent, BrowserControl},
};

/// How long `Target.createTarget` waits for its pane's page to start, within
/// the five seconds clients commonly allow.
const OPEN_DEADLINE: Duration = Duration::from_millis(4500);

/// How often agents' approvals are read again while they hold connections.
/// A session's permission mode changes in its provider, with no edit of the
/// model to wake a reconcile, so a connection outlives a limit placed on its
/// session by at most this long.
const APPROVALS_RECHECK: Duration = Duration::from_secs(1);

/// The daemon's side of agents' browser driving: the endpoint, the hub and
/// the thread that keeps the hub's view of who controls each pane current.
pub(in crate::host) struct Bridge {
    service: Arc<Service>,
    hub: Mutex<Hub>,
    host: Weak<HostLock>,
    reconcile: mpsc::SyncSender<()>,
    /// The authority each agent grant was last minted with, through which
    /// its connections' approvals are read again.
    authorities: Mutex<HashMap<Grant, Authority>>,
}

/// The hub, held. Letting go tells windows of any change in which of their
/// panes agents are connected to, whatever the holder did.
struct HubGuard<'a>(MutexGuard<'a, Hub>);

impl std::ops::Deref for HubGuard<'_> {
    type Target = Hub;
    fn deref(&self) -> &Hub {
        &self.0
    }
}

impl std::ops::DerefMut for HubGuard<'_> {
    fn deref_mut(&mut self) -> &mut Hub {
        &mut self.0
    }
}

impl Drop for HubGuard<'_> {
    fn drop(&mut self) {
        self.0.report();
    }
}

impl Bridge {
    fn hub(&self) -> HubGuard<'_> {
        HubGuard(self.hub.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Asks for the hub's owners to be read again, as after an edit that
    /// may have opened, closed or handed over a pane or ended a session.
    pub(in crate::host) fn owners_changed(&self) {
        let _ = self.reconcile.try_send(());
    }

    /// Runs work a message asked for, outside the hub's lock.
    fn run(self: &Arc<Self>, work: Work) {
        let bridge = self.clone();
        let spawned = thread::Builder::new()
            .name("browser-cdp-work".into())
            .spawn(move || bridge.perform(work));
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start a browser pane operation");
        }
    }

    fn perform(&self, work: Work) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let (client, id) = work.asker();
        let grant = self
            .hub()
            .grants()
            .into_iter()
            .find_map(|(key, grant)| (key == client).then_some(grant));
        // A connection that closed while its command waited has it done for
        // no one.
        let Some(grant) = grant else {
            return;
        };
        if matches!(grant, Grant::Lineage { .. }) && !self.may_drive(&host, grant) {
            self.hub()
                .reply(client, Hub::reply_error(id, NOW_SANDBOXED), true);
            self.owners_changed();
            return;
        }
        match work {
            Work::Open {
                client,
                id,
                lineage,
                session,
                url,
            } => {
                let answer = match super::workspace::open_browser_for(&host, lineage, session, url)
                {
                    Ok(browser) => {
                        self.owners_changed();
                        self.await_target(client, browser).map_or_else(
                            || {
                                Hub::reply_error(
                                    id,
                                    &format!(
                                        "Browser pane {browser} opened, but its page did not start in time; find it with Target.getTargets once the window shows it"
                                    ),
                                )
                            },
                            |target| Hub::reply_result(id, serde_json::json!({ "targetId": target })),
                        )
                    }
                    Err(message) => Hub::reply_error(id, &message),
                };
                self.hub().reply(client, answer, true);
            }
            Work::Close {
                client,
                id,
                lineage,
                browser,
            } => {
                let answer = match super::workspace::close_browser_for(&host, lineage, browser) {
                    Ok(()) => Hub::reply_result(id, serde_json::json!({ "success": true })),
                    Err(message) => Hub::reply_error(id, &message),
                };
                self.owners_changed();
                self.hub().reply(client, answer, true);
            }
        }
    }

    /// The target pane `browser` becomes once the window starts its page and
    /// the hub sees it as `client`'s.
    fn await_target(&self, client: ClientKey, browser: crate::model::BrowserId) -> Option<String> {
        let deadline = Instant::now() + OPEN_DEADLINE;
        loop {
            if let Some(target) = self.hub().target_of(client, browser) {
                return Some(target);
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reads who controls each pane, which lineages each connection
    /// controls, and whose sessions ended, and gives the hub the result.
    /// When any of it can't be read, every pane is hidden until it can.
    fn reconcile(&self) -> Result<(), String> {
        let result = self.read_owners();
        if result.is_err() {
            self.hub().forget_owners();
        }
        result
    }

    fn read_owners(&self) -> Result<(), String> {
        let Some(host) = self.host.upgrade() else {
            return Ok(());
        };
        let (clients, read_at) = {
            let hub = self.hub();
            (hub.lineages(), hub.epoch())
        };
        let mut lineages: Vec<Lineage> = clients.iter().map(|(_, lineage)| *lineage).collect();
        lineages.extend(self.service.lineages());
        lineages.sort_unstable();
        lineages.dedup();
        let owners = super::workspace::browser_agents(&host).map_err(|e| e.message)?;
        let owning: HashSet<Lineage> = owners
            .iter()
            .filter(|agent| agent.control == BrowserControl::Agent)
            .map(|agent| agent.lineage)
            .collect();
        let mut live = HashMap::new();
        let mut controls: HashMap<Lineage, HashSet<Lineage>> = HashMap::new();
        for lineage in &lineages {
            let alive = super::workspace::lineage_live(&host, *lineage).map_err(|e| e.message)?;
            live.insert(*lineage, alive);
            if alive {
                controls.insert(
                    *lineage,
                    super::agent_execution::terminals::controlled_lineages(
                        &host, *lineage, &owning,
                    )?,
                );
            }
        }
        for (lineage, alive) in &live {
            if !alive {
                self.service.revoke(*lineage);
            }
        }
        let mut ended: Vec<(ClientKey, &str)> = clients
            .iter()
            .filter(|(_, lineage)| live.get(lineage) == Some(&false))
            .map(|(key, _)| (*key, SESSION_ENDED))
            .collect();
        // Approvals are read again for every connection, since the person
        // may have limited a session's after its endpoint was minted.
        let grants = self.hub().grants();
        let active_grants: HashSet<Grant> = grants.iter().map(|(_, grant)| *grant).collect();
        let pending_grants = self.service.pending_grants();
        for (key, grant) in grants {
            if matches!(grant, Grant::Lineage { .. })
                && !ended.iter().any(|(ended, _)| *ended == key)
                && !self.may_drive(&host, grant)
            {
                ended.push((key, NOW_SANDBOXED));
            }
        }
        self.authorities().retain(|grant, _| match grant {
            Grant::Lineage {
                lineage,
                approval: Some(_),
                ..
            } => {
                live.get(lineage) != Some(&false)
                    && (active_grants.contains(grant) || pending_grants.contains(grant))
            }
            Grant::Lineage {
                lineage,
                approval: None,
                ..
            } => live.get(lineage) != Some(&false),
            Grant::Person => false,
        });
        let per_client = clients
            .iter()
            .filter_map(|(key, lineage)| Some((*key, controls.get(lineage)?.clone())))
            .collect();
        self.hub().set_owners(&owners, per_client, &ended, read_at);
        Ok(())
    }

    /// Closes the connections whose sessions may no longer drive browser
    /// panes, as a reconcile would, without reading the panes' owners.
    fn recheck_approvals(&self) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        // Approvals are read outside the hub's lock.
        let grants = self.hub().grants();
        let limited: Vec<(ClientKey, &str)> = grants
            .into_iter()
            .filter(|(_, grant)| {
                matches!(grant, Grant::Lineage { .. }) && !self.may_drive(&host, *grant)
            })
            .map(|(key, _)| (key, NOW_SANDBOXED))
            .collect();
        if !limited.is_empty() {
            self.hub().end(&limited);
        }
    }

    /// The person took pane `browser` over: the agents driving it are
    /// detached now.
    pub(in crate::host) fn taken_over(&self, browser: crate::model::BrowserId) {
        self.hub().taken_over(browser);
    }

    /// How many times the person took a pane over.
    #[cfg(test)]
    pub(in crate::host) fn take_overs(&self) -> u64 {
        self.hub().epoch()
    }

    fn authorities(&self) -> MutexGuard<'_, HashMap<Grant, Authority>> {
        self.authorities.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(in crate::host) fn pending_grants(&self) -> Vec<Grant> {
        self.service.pending_grants().into_iter().collect()
    }

    /// Forgets a one-connection sandbox approval once its connection closes or
    /// fails to attach.
    pub(in crate::host) fn forget_approved_grant(&self, grant: Grant) {
        if matches!(
            grant,
            Grant::Lineage {
                approval: Some(_),
                ..
            }
        ) {
            self.authorities().remove(&grant);
        }
    }

    /// Whether `grant`'s session may still drive browser panes, as minting
    /// its endpoint required.
    pub(in crate::host) fn may_drive(&self, host: &SharedHost, grant: Grant) -> bool {
        let Some(authority) = self.authorities().get(&grant).cloned() else {
            return false;
        };
        match grant {
            Grant::Lineage {
                approval: Some(_), ..
            } => super::agent_execution::terminals::may_drive_browsers_approved(host, &authority),
            Grant::Lineage { approval: None, .. } => {
                super::agent_execution::terminals::may_drive_browsers(host, &authority)
            }
            Grant::Person => true,
        }
    }

    /// Which lineages `lineage` controls among those owning panes, read for a
    /// connection before it is admitted.
    fn controls(&self, lineage: Lineage) -> Result<HashSet<Lineage>, String> {
        let host = self.host.upgrade().ok_or("The daemon is stopping")?;
        let owners: Vec<BrowserAgent> =
            super::workspace::browser_agents(&host).map_err(|e| e.message)?;
        let owning: HashSet<Lineage> = owners.iter().map(|agent| agent.lineage).collect();
        super::agent_execution::terminals::controlled_lineages(&host, lineage, &owning)
    }

    /// The working directory of the session a grant was minted for.
    fn directory(&self, grant: Grant) -> Option<std::path::PathBuf> {
        let Grant::Lineage {
            session: Some(session),
            ..
        } = grant
        else {
            return None;
        };
        let host = self.host.upgrade()?;
        host.session_working_directory(session)
    }
}

/// The daemon's bridge, made the first time a window relays its browser or
/// an agent asks for an endpoint.
pub(in crate::host) fn bridge(host: &SharedHost) -> Arc<Bridge> {
    host.services().get_or_init_browser_cdp(|| {
        let (reconcile, wakes) = mpsc::sync_channel(1);
        let bridge = Arc::new_cyclic(|bridge: &Weak<Bridge>| {
            let serving = bridge.clone();
            Bridge {
                service: Service::new(Arc::new(move |grant, socket| {
                    if let Some(bridge) = serving.upgrade() {
                        connection::serve(&bridge, grant, socket);
                    }
                })),
                hub: Mutex::new(Hub::default()),
                host: Arc::downgrade(host),
                reconcile,
                authorities: Mutex::default(),
            }
        });
        let reconciling = Arc::downgrade(&bridge);
        let started = thread::Builder::new()
            .name("browser-cdp-owners".into())
            .spawn(move || {
                loop {
                    let woken = match wakes.recv_timeout(APPROVALS_RECHECK) {
                        Ok(()) => true,
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    };
                    let Some(bridge) = reconciling.upgrade() else {
                        return;
                    };
                    if !woken {
                        bridge.recheck_approvals();
                    } else if let Err(error) = bridge.reconcile() {
                        tracing::warn!(%error, "could not read who controls the agents' browser panes");
                    }
                }
            });
        if let Err(error) = started {
            tracing::error!(%error, "could not start reading browser pane owners");
        }
        bridge
    })
}

/// A one-use endpoint URL for `grant`, starting the endpoint the first time.
/// An agent's `authority` is kept to read its approvals again while its
/// connections last.
pub(in crate::host) fn mint(
    host: &SharedHost,
    grant: Grant,
    authority: Option<Authority>,
) -> Result<String, String> {
    let bridge = bridge(host);
    // Mint the token before recording its authority so `read_owners()` never
    // observes an authority whose token is not yet in `pending_grants()` (and
    // a mint failure never leaks an entry).
    let url = bridge.service.mint(grant)?;
    if let (Grant::Lineage { .. }, Some(authority)) = (grant, authority) {
        bridge.authorities().insert(grant, authority);
    }
    Ok(url)
}

/// Relays a window's browser through `socket`, until either side ends it.
pub(in crate::host) fn relay(host: &SharedHost, socket: UnixStream) -> Result<(), String> {
    let bridge = bridge(host);
    bridge.owners_changed();
    relay::attach(bridge, socket)
}
