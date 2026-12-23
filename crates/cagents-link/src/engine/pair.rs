//! The dialling side of pairing. It saves nothing itself: `cagents` starts
//! it, shows its code, and keeps what it is granted.
use super::*;
use crate::{
    link::ENDPOINT_KEY,
    pairing::{
        FromDialler, FromHost, FromPair, INVITATION_LASTS, Nonce, PairingFailure, ToPair, code,
    },
};
use iroh::endpoint::TransportErrorCode;
use tokio::io::{AsyncBufRead, AsyncWrite, BufReader};

const LOST: PairingFailure = PairingFailure::Interrupted;
/// TLS's `no_application_protocol`: the computer is there, and not inviting.
const NOT_PAIRING: u8 = 120;

/// Pairs with the computer whose invitation `input` brings, as the endpoint
/// whose key is in `directory`.
pub async fn run(
    directory: &Path,
    settings: &Path,
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> io::Result<()> {
    let last = match attempt(directory, settings, input, output).await {
        Ok(()) => FromPair::Paired,
        Err(reason) => FromPair::Failed { reason },
    };
    wire::send(output, &last).await
}

async fn attempt(
    directory: &Path,
    settings: &Path,
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> Result<(), PairingFailure> {
    let Ok(ToPair::Start {
        invitation,
        name,
        ssh_key,
    }) = wire::receive(input).await
    else {
        return Err(LOST);
    };
    if !switched_on(settings) {
        return Err(PairingFailure::Link(Failure::Off));
    }
    let broken = |_| PairingFailure::Link(Failure::Broken);
    let relays = relays(&invitation.relays).map_err(broken)?;
    let endpoint = bind(
        read_key(&directory.join(ENDPOINT_KEY)).map_err(broken)?,
        relays.clone(),
        &[],
        Vec::new(),
    )
    .await
    .map_err(broken)?;
    let peer = EndpointId::from_bytes(invitation.endpoint.as_bytes())
        .map_err(|_| PairingFailure::Link(Failure::Unreadable))?;
    let connection = dial(&endpoint, peer, &relays, &invitation.addresses, PAIR)
        .await
        .map_err(|reason| match reason {
            Some(ConnectionError::ConnectionClosed(close))
                if close.error_code == TransportErrorCode::crypto(NOT_PAIRING) =>
            {
                PairingFailure::InvitationClosed
            }
            _ => PairingFailure::Link(silence(&invitation.addresses)),
        })?;
    let exchange = exchange(
        &connection,
        peer_id(endpoint.id()),
        FromHello {
            peer: invitation.endpoint,
            secret: invitation.secret,
            name,
            ssh_key,
        },
        input,
        output,
    );
    let result = tokio::time::timeout(2 * INVITATION_LASTS, exchange)
        .await
        .unwrap_or(Err(PairingFailure::TimedOut));
    let code = match result {
        Ok(()) => 0,
        Err(PairingFailure::TimedOut) => TOO_LONG,
        Err(_) => DECLINED,
    };
    connection.close(code.into(), b"");
    // Lets the other computer hear it before this process ends.
    let _ = tokio::time::timeout(Duration::from_secs(2), endpoint.close()).await;
    result
}

struct FromHello {
    peer: PeerId,
    secret: Nonce,
    name: String,
    ssh_key: String,
}

async fn exchange(
    connection: &Connection,
    id: PeerId,
    hello: FromHello,
    input: &mut (impl AsyncBufRead + Unpin),
    output: &mut (impl AsyncWrite + Unpin),
) -> Result<(), PairingFailure> {
    let lost = |_: io::Error| ended(connection.close_reason());
    let (mut send, receive) = connection
        .open_bi()
        .await
        .map_err(|reason| ended(Some(reason)))?;
    let mut receive = BufReader::new(receive);
    let ours = Nonce::random().map_err(|_| LOST)?;
    let FromHello {
        peer,
        secret,
        name,
        ssh_key,
    } = hello;
    let greeting = FromDialler::Hello {
        secret,
        name,
        ssh_key: ssh_key.clone(),
        commitment: ours.commitment(),
    };
    wire::send(&mut send, &greeting).await.map_err(lost)?;
    let FromHost::Welcome { nonce: theirs } = wire::receive(&mut receive).await.map_err(lost)?
    else {
        return Err(LOST);
    };
    wire::send(&mut send, &FromDialler::Reveal { nonce: ours })
        .await
        .map_err(lost)?;
    let code = code(peer, id, &ssh_key, theirs, ours);
    wire::send(output, &FromPair::Code { code })
        .await
        .map_err(|_| LOST)?;

    told(connection, input, &ToPair::Confirm).await?;
    wire::send(&mut send, &FromDialler::Confirm)
        .await
        .map_err(lost)?;
    let FromHost::Accepted(grant) = wire::receive(&mut receive).await.map_err(lost)? else {
        return Err(LOST);
    };
    wire::send(output, &FromPair::Accepted(grant))
        .await
        .map_err(|_| LOST)?;
    told(connection, input, &ToPair::Saved).await?;
    wire::send(&mut send, &FromDialler::Saved)
        .await
        .map_err(lost)?;
    // The other computer ends it once it knows.
    match connection.closed().await {
        ConnectionError::ApplicationClosed(close) if close.error_code == 0_u32.into() => Ok(()),
        reason => Err(ended(Some(reason))),
    }
}

/// Waits for `cagents` to say `expected`, unless the other computer ends it
/// first. The command ending instead is the person declining.
async fn told(
    connection: &Connection,
    input: &mut (impl AsyncBufRead + Unpin),
    expected: &ToPair,
) -> Result<(), PairingFailure> {
    tokio::select! {
        told = wire::receive::<ToPair>(input) => match told {
            Ok(told) if told == *expected => Ok(()),
            _ => Err(PairingFailure::Declined),
        },
        reason = connection.closed() => Err(ended(Some(reason))),
    }
}

/// Why the other computer ended a pairing.
pub(super) fn ended(reason: Option<ConnectionError>) -> PairingFailure {
    let Some(ConnectionError::ApplicationClosed(close)) = reason else {
        return LOST;
    };
    let code = close.error_code;
    if code == NO_INVITATION.into() {
        PairingFailure::InvitationClosed
    } else if code == DECLINED.into() {
        PairingFailure::Declined
    } else if code == TOO_LONG.into() {
        PairingFailure::TimedOut
    } else {
        LOST
    }
}
