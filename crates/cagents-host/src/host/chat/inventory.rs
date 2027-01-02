//! Overflow pages from the same projection as the ordinary ChatList reply.
use super::{ClientId, Session, SharedHost, error, retryable_unavailable};
use crate::{
    model::HostSessionProof,
    terminal_ipc::{
        CHAT_INVENTORY_PAGES_PROTOCOL, ChatInventoryPage, LIST_PAGE_BYTES,
        MAX_CHAT_INVENTORY_BYTES, MAX_FRAME_BYTES, ProtocolError, ServerEnvelopeRef, ServerMessage,
        ServerResponse,
    },
};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const MAX_RETAINED_BYTES: usize = 2 * MAX_CHAT_INVENTORY_BYTES;
const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(in crate::host) struct Transfers {
    active: BTreeMap<ClientId, Snapshot>,
}

/// Leaf-locked handle to the host's chat inventory overflow [`Transfers`],
/// shared between `HostLock` and `HostState` so listing and paging never
/// contend on `HostMutex<HostState>`.
///
/// Lock order: if both `HostMutex<HostState>` and this lock are held (such as
/// during client disconnect), `HostMutex<HostState>` is always acquired first.
#[derive(Clone, Default)]
pub(in crate::host) struct SharedTransfers(Arc<Mutex<Transfers>>);

impl SharedTransfers {
    pub(in crate::host) fn remove(&self, client: ClientId) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(client);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Transfers> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
}

struct Snapshot {
    receipt: Uuid,
    offset: u32,
    remaining: VecDeque<Session>,
    encoded_bytes: usize,
    expires: Instant,
}

impl Snapshot {
    fn page(&mut self) -> Result<ServerResponse, ProtocolError> {
        let mut sessions = Vec::new();
        let mut used = 0;
        while let Some(session) = self.remaining.front() {
            let size = postcard::experimental::serialized_size(session)
                .ok()
                .filter(|size| *size <= super::super::client::LIST_REPLY_LIMIT)
                .ok_or_else(|| error("A chat inventory descriptor exceeds an IPC frame"))?;
            if !sessions.is_empty() && used + size > LIST_PAGE_BYTES {
                break;
            }
            used += size;
            sessions.push(
                self.remaining
                    .pop_front()
                    .expect("inspected the first session"),
            );
        }
        let page = ChatInventoryPage {
            receipt: self.receipt,
            offset: self.offset,
            complete: self.remaining.is_empty(),
            sessions,
        };
        self.offset += page.sessions.len() as u32;
        Ok(ServerResponse::ChatListedPage(page))
    }
}

impl Transfers {
    pub(in crate::host) fn remove(&mut self, client: ClientId) {
        self.active.remove(&client);
    }

    fn prune(&mut self, now: Instant) {
        self.active.retain(|_, snapshot| snapshot.expires > now);
    }

    fn begin(
        &mut self,
        client: ClientId,
        sessions: Vec<Session>,
        encoded_bytes: usize,
        now: Instant,
    ) -> Result<ServerResponse, ProtocolError> {
        self.prune(now);
        let retained = self
            .active
            .values()
            .map(|snapshot| snapshot.encoded_bytes)
            .sum::<usize>();
        if retained + encoded_bytes > MAX_RETAINED_BYTES {
            return Err(retryable_unavailable(
                "Other chat inventories are still being read. Try again shortly",
            ));
        }
        let mut snapshot = Snapshot {
            receipt: Uuid::new_v4(),
            offset: 0,
            remaining: sessions.into(),
            encoded_bytes,
            expires: now + SNAPSHOT_LIFETIME,
        };
        let page = snapshot.page()?;
        if !snapshot.remaining.is_empty() {
            self.active.insert(client, snapshot);
        }
        Ok(page)
    }
}

pub(in crate::host) fn reply(
    host: &SharedHost,
    client: ClientId,
    version: u16,
    proof: &HostSessionProof,
    request_id: u64,
    mut sessions: Vec<Session>,
) -> Result<ServerResponse, ProtocolError> {
    // Before the inventory is measured and paged by offset.
    crate::agent::for_older::keep_known(version, &mut sessions);
    let message = ServerMessage::Response {
        response: ServerResponse::ChatListed { sessions },
    };
    let envelope = ServerEnvelopeRef {
        version,
        request_id: Some(request_id),
        proof,
        message: &message,
    };
    let size = postcard::experimental::serialized_size(&envelope).map_err(|_| {
        crate::host::client::older_clients::older_client(version).map_or_else(
            || error("Could not encode the chat inventory"),
            |client| client.refusal(),
        )
    })?;
    let ServerMessage::Response {
        response: ServerResponse::ChatListed { sessions },
    } = message
    else {
        unreachable!("measured the chat inventory");
    };

    let mut transfers = host.chat_inventory_transfers().lock();
    transfers.remove(client);
    if size <= MAX_FRAME_BYTES {
        return Ok(ServerResponse::ChatListed { sessions });
    }
    if version < CHAT_INVENTORY_PAGES_PROTOCOL {
        return Err(error(
            "The chat inventory is too large for this client. Update cagents to list it",
        ));
    }
    if size > MAX_CHAT_INVENTORY_BYTES {
        return Err(error("The chat inventory exceeds the listing size limit"));
    }
    transfers.begin(client, sessions, size, Instant::now())
}

pub(super) fn read(
    host: &SharedHost,
    client: ClientId,
    receipt: Uuid,
    offset: u32,
) -> Result<ServerResponse, ProtocolError> {
    let mut transfers = host.chat_inventory_transfers().lock();
    transfers.prune(Instant::now());
    let snapshot = transfers.active.get_mut(&client).ok_or_else(|| {
        retryable_unavailable("The chat inventory transfer ended. Start the listing again")
    })?;
    if snapshot.receipt != receipt || snapshot.offset != offset {
        return Err(error(
            "The chat inventory cursor is invalid for this transfer",
        ));
    }
    let page = snapshot.page();
    if page.is_err() || snapshot.remaining.is_empty() {
        transfers.remove(client);
    }
    page
}
