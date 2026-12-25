//! The sessions on linked devices, as `ls --all` lists them beside this
//! computer's.

use super::super::{budget, format};
use super::*;
use cagents::agent_execution::directory::{Delegation, Shown};
use cagents::device_trust::{DeviceSessions, DirectoryRow, RelayState, RowOwner, RowState};
use std::collections::{BTreeSet, btree_map::Entry as Slot};

/// What a listing adds to the sessions of linked devices it lists, and says
/// of the devices whose sessions it can't.
#[derive(Debug, Default)]
pub(super) struct Elsewhere {
    remotes: BTreeMap<TerminalId, Remote>,
    notes: Vec<String>,
}

/// Where a listed session of a linked device runs, and what of it a
/// [`Member`] can't hold.
#[derive(Debug)]
pub(super) struct Remote {
    /// The device as this computer's link names it.
    device: String,
    /// Other devices that list a session of the same ID.
    also: Vec<String>,
    /// As the device names it, since this release may not know it. Absent
    /// for a plain shell.
    pub(super) provider: Option<String>,
    pub(super) state: Option<&'static str>,
}

impl Remote {
    /// `id` as `send`, `transcript` and `agent` take it here.
    pub(super) fn handle(&self, id: &str) -> String {
        format!("{}:{id}", self.device)
    }

    /// Each device that lists the session, the one its handle names first.
    pub(super) fn devices(&self) -> String {
        let mut devices = self.device.clone();
        for other in &self.also {
            devices.push_str(", ");
            devices.push_str(other);
        }
        devices
    }
}

impl Elsewhere {
    /// Adds the sessions of `devices` to `directory`, but any whose ID it
    /// already lists: what runs here is never said to run elsewhere. One ID
    /// two devices list is listed once, as the caller's own agent where one
    /// says so, and names both.
    pub(super) fn join(devices: Vec<DeviceSessions>, directory: &mut Sessions) -> Self {
        let here: BTreeSet<TerminalId> = directory
            .caller
            .iter()
            .chain(&directory.sessions)
            .map(|member| member.session.id)
            .collect();
        let mut elsewhere = Self::default();
        let mut claims = Vec::new();
        for device in devices {
            elsewhere.notes.extend(note(&device));
            let name = device.device;
            claims.extend(device.rows.into_iter().map(|row| (name.clone(), row)));
        }
        claims.sort_by_key(|(_, claim)| !claim.yours);
        for (device, claim) in claims {
            if here.contains(&claim.row.session) {
                continue;
            }
            match elsewhere.remotes.entry(claim.row.session) {
                Slot::Occupied(mut listed) => listed.get_mut().also.push(device),
                Slot::Vacant(slot) => {
                    slot.insert(Remote {
                        device,
                        also: Vec::new(),
                        provider: claim.row.provider.clone(),
                        state: (claim.row.provider.is_some()
                            || claim.row.state != RowState::Unknown)
                            .then(|| Shown::from(claim.row.state).word()),
                    });
                    directory.sessions.push(member(claim.row, claim.yours));
                }
            }
        }
        elsewhere
    }

    pub(super) fn get(&self, session: TerminalId) -> Option<&Remote> {
        self.remotes.get(&session)
    }

    /// A line for each device whose sessions are not all listed, no wider
    /// than `width`.
    pub(super) fn notes(&self, width: usize) -> impl Iterator<Item = String> + '_ {
        self.notes.iter().map(move |note| {
            let note = format::clip(note, width.saturating_sub(2));
            format!("({note})")
        })
    }

    /// Adds to `row`, which reports `member`, the device it runs on.
    pub(super) fn annotate(&self, row: &mut Value, member: &Member) {
        let Some(remote) = self.get(member.session.id) else {
            return;
        };
        row["device"] = json!(remote.device);
        if member.session.provider.is_none() && remote.provider.is_some() {
            row["provider"] = json!(remote.provider);
            row["state"] = json!(remote.state.map(|state| state.replace(' ', "_")));
        }
    }
}

/// Why a listing lacks sessions of `device`, where it does.
fn note(device: &DeviceSessions) -> Option<String> {
    let name = &device.device;
    match &device.state {
        RelayState::Connected => {
            let left_out = usize::try_from(device.left_out).unwrap_or(usize::MAX);
            budget::more(left_out, budget::CHATS_AND_TERMINALS, "")
                .map(|more| format!("{more} on {name}"))
        }
        RelayState::Connecting => Some(format!(
            "still connecting to {name}, so what runs there isn't listed yet"
        )),
        RelayState::NeedsUpdate => Some(format!(
            "{name} needs a newer cagents before what runs there can be listed; update it with `cagents device update {name}`"
        )),
        RelayState::BackingOff { reason } => Some(format!(
            "{name} is out of reach, so what runs there isn't listed: {}",
            format::plain(reason)
        )),
    }
}

/// `row` as a listing takes this computer's own sessions. `yours` says the
/// caller owns it.
fn member(row: DirectoryRow, yours: bool) -> Member {
    let (state, standing) = row.state.evidence();
    let delegation = match (row.owner, row.agent) {
        (RowOwner::Yours(owner), Some(agent)) if yours => Some(Delegation {
            agent,
            owner: Owner::Session(owner),
            run: row.run,
            run_state: None,
        }),
        _ => None,
    };
    Member {
        session: Entry {
            id: row.session,
            surface: if row.terminal {
                Surface::Terminal
            } else {
                Surface::Chat
            },
            provider: row.provider.as_deref().and_then(|provider| {
                cagents::control::grammar::agents::parse_provider(provider).ok()
            }),
            title: row.title.or(row.name),
            channel: None,
            view_scope: None,
            channel_repository: None,
            lineage_channel: None,
            state,
            directory: None,
            worktree: None,
            project: None,
            project_name: row.project,
            delegation,
            relation: if yours {
                Relation::Child
            } else {
                Relation::Peer
            },
            lineage: row.lineage,
        },
        exited: row.state == RowState::Exited,
        failure: None,
        active_at: None,
        limit: None,
        account: None,
        cache: None,
        context: None,
        request: None,
        background: None,
        standing,
    }
}
