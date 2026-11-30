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
use hub::{ClientKey, Hub, Work};
use service::Service;

use super::state::{HostLock, SharedHost};
use crate::{
    agent_execution::Lineage,
    browser_agent::{BrowserAgent, BrowserControl},
};

/// How long `Target.createTarget` waits for its pane's page to start, within
/// the five seconds clients commonly allow.
const OPEN_DEADLINE: Duration = Duration::from_millis(4500);

/// The daemon's side of agents' browser driving: the endpoint, the hub and
/// the thread that keeps the hub's view of who controls each pane current.
pub(in crate::host) struct Bridge {
    service: Arc<Service>,
    hub: Mutex<Hub>,
    host: Weak<HostLock>,
    reconcile: mpsc::SyncSender<()>,
}

impl Bridge {
    fn hub(&self) -> MutexGuard<'_, Hub> {
        self.hub.lock().unwrap_or_else(|p| p.into_inner())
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
        match work {
            Work::Open {
                client,
                id,
                lineage,
                session,
                url,
            } => {
                let answer = match super::workspace::open_browser_for(&host, lineage, session, url) {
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
    fn reconcile(&self) -> Result<(), String> {
        let Some(host) = self.host.upgrade() else {
            return Ok(());
        };
        let clients = self.hub().lineages();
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
                    super::agent_execution::terminals::controlled_lineages(&host, *lineage, &owning)?,
                );
            }
        }
        for (lineage, alive) in &live {
            if !alive {
                self.service.revoke(*lineage);
            }
        }
        let ended: Vec<ClientKey> = clients
            .iter()
            .filter(|(_, lineage)| live.get(lineage) == Some(&false))
            .map(|(key, _)| *key)
            .collect();
        let per_client = clients
            .iter()
            .filter_map(|(key, lineage)| Some((*key, controls.get(lineage)?.clone())))
            .collect();
        self.hub().set_owners(&owners, per_client, &ended);
        Ok(())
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
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        state.session_working_directory(session)
    }
}

/// The daemon's bridge, made the first time a window relays its browser or
/// an agent asks for an endpoint.
pub(in crate::host) fn bridge(host: &SharedHost) -> Arc<Bridge> {
    let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(bridge) = &state.browser_cdp {
        return bridge.clone();
    }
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
        }
    });
    let reconciling = Arc::downgrade(&bridge);
    let started = thread::Builder::new()
        .name("browser-cdp-owners".into())
        .spawn(move || {
            while wakes.recv().is_ok() {
                let Some(bridge) = reconciling.upgrade() else {
                    return;
                };
                if let Err(error) = bridge.reconcile() {
                    tracing::warn!(%error, "could not read who controls the agents' browser panes");
                }
            }
        });
    if let Err(error) = started {
        tracing::error!(%error, "could not start reading browser pane owners");
    }
    state.browser_cdp = Some(bridge.clone());
    bridge
}

/// A one-use endpoint URL for `grant`, starting the endpoint the first time.
pub(in crate::host) fn mint(host: &SharedHost, grant: Grant) -> Result<String, String> {
    bridge(host).service.mint(grant)
}

/// Relays a window's browser through `socket`, until either side ends it.
pub(in crate::host) fn relay(host: &SharedHost, socket: UnixStream) -> Result<(), String> {
    let bridge = bridge(host);
    bridge.owners_changed();
    relay::attach(bridge, socket)
}
