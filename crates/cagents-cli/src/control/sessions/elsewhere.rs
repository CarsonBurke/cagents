//! The sessions on linked devices, as `ls --all` and `ls --attention` list
//! them beside this computer's, and as a plain `ls` counts them.

use super::super::{budget, format};
use super::*;
use cagents::agent_execution::{
    directory::{Delegation, Shown},
    topology::SessionFilter,
};
use cagents::device_trust::{DeviceSessions, DirectoryRow, RelayState, RowOwner, RowState};
use std::collections::{BTreeSet, btree_map::Entry as Slot};

/// What a listing adds to the sessions of linked devices it lists, and says
/// of the devices whose sessions it can't.
#[derive(Debug, Default)]
pub(super) struct Elsewhere {
    remotes: BTreeMap<TerminalId, Remote>,
    /// Each linked device agents here may use, without its rows.
    devices: Vec<DeviceSessions>,
    /// Why the devices could not be read.
    unread: Option<String>,
    /// Where the listing only counts what runs on the devices, how many on
    /// each it would list, and what it lists.
    counted: Option<Counted>,
}

/// What a listing that leaves out linked devices says runs there.
#[derive(Debug)]
struct Counted {
    filter: SessionFilter,
    on: BTreeMap<String, usize>,
}

/// Where a listed session of a linked device runs, and what of it a
/// [`Member`] can't hold.
#[derive(Debug)]
pub(super) struct Remote {
    /// The device as this computer's link names it.
    device: String,
    /// Other devices that list a session of the same ID.
    also: Vec<String>,
    /// As the device names it, since this release may not know it.
    pub(super) provider: Option<String>,
    /// Whether it is a plain shell: a chat always has a provider, even one
    /// the device could not name.
    pub(super) shell: bool,
    pub(super) state: Option<&'static str>,
}

impl Remote {
    /// `id` as `send`, `transcript` and `agent` take it here. Nothing takes
    /// a plain shell's so.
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
    pub(super) fn join(
        devices: Result<Vec<DeviceSessions>, String>,
        directory: &mut Sessions,
    ) -> Self {
        let here: BTreeSet<TerminalId> = directory
            .caller
            .iter()
            .chain(&directory.sessions)
            .map(|member| member.session.id)
            .collect();
        let mut elsewhere = Self::default();
        match devices {
            Ok(devices) => elsewhere.devices = devices,
            Err(error) => elsewhere.unread = Some(error),
        }
        let mut claims = Vec::new();
        for device in &mut elsewhere.devices {
            let rows = std::mem::take(&mut device.rows);
            claims.extend(rows.into_iter().map(|row| (device.device.clone(), row)));
        }
        claims.sort_by_key(|(_, claim)| !claim.yours);
        for (device, claim) in claims {
            if here.contains(&claim.row.session) {
                continue;
            }
            match elsewhere.remotes.entry(claim.row.session) {
                Slot::Occupied(mut listed) => listed.get_mut().also.push(device),
                Slot::Vacant(slot) => {
                    let shell = claim.row.terminal && claim.row.provider.is_none();
                    slot.insert(Remote {
                        device,
                        also: Vec::new(),
                        provider: claim.row.provider.clone(),
                        shell,
                        state: (!shell || claim.row.state != RowState::Unknown)
                            .then(|| Shown::from(claim.row.state).word()),
                    });
                    directory.sessions.push(member(claim.row, claim.yours));
                }
            }
        }
        elsewhere
    }

    /// Takes the devices' sessions out of `directory` again, keeping how many
    /// of each device's `filter` would list. One that two devices list counts
    /// once, for the first.
    pub(super) fn count_only(&mut self, directory: &mut Sessions, filter: SessionFilter) {
        let mut on: BTreeMap<String, usize> = BTreeMap::new();
        directory.sessions.retain(|member| {
            let Some(remote) = self.remotes.get(&member.session.id) else {
                return true;
            };
            if filter.matches(member) {
                *on.entry(remote.device.clone()).or_default() += 1;
            }
            false
        });
        self.remotes.clear();
        // Whether the filter would list those there was no room for is
        // unknown.
        if !filter.is_active() {
            for device in &mut self.devices {
                let left_out = std::mem::take(&mut device.left_out);
                if left_out > 0 {
                    *on.entry(device.device.clone()).or_default() += left_out as usize;
                }
            }
        }
        self.counted = Some(Counted { filter, on });
    }

    /// Whether sessions on devices are counted rather than listed.
    pub(super) fn counts(&self) -> bool {
        self.counted
            .as_ref()
            .is_some_and(|counted| !counted.on.is_empty())
    }

    pub(super) fn get(&self, session: TerminalId) -> Option<&Remote> {
        self.remotes.get(&session)
    }

    /// Whether `member` is a plain shell, here or on a device.
    pub(super) fn is_shell(&self, member: &Member) -> bool {
        self.get(member.session.id)
            .map_or(member.session.provider.is_none(), |remote| remote.shell)
    }

    /// The word for what `member` is doing, here or on a device.
    pub(super) fn state(&self, member: &Member) -> Option<&'static str> {
        self.get(member.session.id)
            .map_or_else(|| member.state_label(), |remote| remote.state)
    }

    /// A line for each device whose sessions are not all listed, no wider
    /// than `width`. Where the listing only counts them, one line has the
    /// counts and one names the devices it can't count.
    pub(super) fn notes(&self, width: usize) -> impl Iterator<Item = String> + '_ {
        self.unread
            .iter()
            .map(|error| {
                format!(
                    "cannot tell what runs on linked devices: {}",
                    format::plain(error)
                )
            })
            .chain(match &self.counted {
                None => self.devices.iter().filter_map(note).collect(),
                Some(counted) => counted.lines(&self.devices),
            })
            .map(move |note| {
                let note = format::clip(&note, width.saturating_sub(2));
                format!("({note})")
            })
    }

    /// Adds to a listing's `data` each linked device and how much of what
    /// runs there it lists, and nothing where there is none.
    pub(super) fn report(&self, data: &mut Value) {
        if !self.devices.is_empty() {
            data["devices"] = self
                .devices
                .iter()
                .map(|device| {
                    let left_out = match &self.counted {
                        None => 0,
                        Some(counted) => counted.on.get(&device.device).copied().unwrap_or(0),
                    };
                    summary(device, left_out + device.left_out as usize)
                })
                .collect();
        }
        if let Some(error) = &self.unread {
            data["devices_unread"] = json!(error);
        }
    }

    /// Adds to `row`, which reports `member`, the device it runs on.
    pub(super) fn annotate(&self, row: &mut Value, member: &Member) {
        let Some(remote) = self.get(member.session.id) else {
            return;
        };
        row["device"] = json!(remote.device);
        if !remote.also.is_empty() {
            row["also_on"] = json!(remote.also);
        }
        // What a member can't say of a provider this release doesn't know.
        if member.session.provider.is_none() && !remote.shell {
            if let Some(provider) = &remote.provider {
                row["provider"] = json!(provider);
            }
            row["state"] = json!(remote.state.map(|state| state.replace(' ', "_")));
        }
    }
}

impl Counted {
    fn lines(&self, devices: &[DeviceSessions]) -> Vec<String> {
        let total: usize = self.on.values().sum();
        let what = match (self.filter.attention, total) {
            (true, 1) => "needs attention",
            (true, _) => "need attention",
            (false, 1) => budget::CHATS_AND_TERMINALS[0],
            (false, _) => budget::CHATS_AND_TERMINALS[1],
        };
        let count = (total > 0).then(|| {
            let on = self.on.iter().map(|(name, count)| (name.clone(), *count));
            format!(
                "+{total} more {what} on linked computers: {}",
                budget::tally(on.collect(), "devices")
            )
        });
        // Named by what they have in common, so that one line holds them.
        let named = |says: &str, is: fn(&RelayState) -> bool| {
            let names: Vec<&str> = devices
                .iter()
                .filter(|device| is(&device.state))
                .map(|device| device.device.as_str())
                .collect();
            (!names.is_empty()).then(|| format!("{says}: {}", names.join(", ")))
        };
        let uncounted: Vec<String> = [
            named("out of reach", |state| {
                matches!(state, RelayState::BackingOff { .. })
            }),
            named("still connecting", |state| {
                matches!(state, RelayState::Connecting)
            }),
            named("needs a newer cagents", |state| {
                matches!(state, RelayState::NeedsUpdate)
            }),
        ]
        .into_iter()
        .flatten()
        .collect();
        let uncounted = (!uncounted.is_empty())
            .then(|| format!("not counted, linked computers {}", uncounted.join("; ")));
        // Only a filtered count leaves these apart.
        let unread = devices
            .iter()
            .filter(|device| device.left_out > 0)
            .map(|device| {
                format!(
                    "{} more on {} not looked at",
                    device.left_out, device.device
                )
            });
        count.into_iter().chain(unread).chain(uncounted).collect()
    }
}

/// `device` as `--json` reports it. Its `state` is `listed` where its
/// sessions are, but for as many as `left_out` says.
fn summary(device: &DeviceSessions, left_out: usize) -> Value {
    let (state, reason) = match &device.state {
        RelayState::Connected => ("listed", None),
        RelayState::Connecting => ("connecting", None),
        RelayState::NeedsUpdate => ("needs_update", None),
        RelayState::BackingOff { reason } => ("unreachable", Some(reason)),
    };
    let mut summary = json!({ "device": device.device, "state": state });
    if let Some(reason) = reason {
        summary["reason"] = json!(format::plain(reason));
    }
    if left_out > 0 {
        summary["left_out"] = json!(left_out);
    }
    summary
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
