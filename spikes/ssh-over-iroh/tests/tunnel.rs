//! Two endpoints and a relay on loopback, with a stand-in for sshd.
#![cfg(feature = "relay")]
use iroh::{Endpoint, EndpointId, SecretKey};
use ssh_over_iroh::{ALPN, Dial, Network, bind, dial, relay, serve};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const LOOPBACK: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);

/// Greets first, as sshd does, then echoes. Counts its connections.
async fn stand_in() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(LOOPBACK).await.unwrap();
    let address = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let counter = count.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                stream.write_all(b"SSH-2.0-test\r\n").await.unwrap();
                let (mut read, mut write) = stream.split();
                let _ = tokio::io::copy(&mut read, &mut write).await;
            });
        }
    });
    (address, count)
}

struct Host {
    endpoint: Endpoint,
    sshd: Arc<AtomicUsize>,
}

async fn host(network: &Network, allowed: &[EndpointId], key: SecretKey) -> Host {
    let (address, sshd) = stand_in().await;
    let endpoint = bind(key, network, vec![ALPN.to_vec()]).await.unwrap();
    tokio::spawn(serve(
        endpoint.clone(),
        allowed.iter().copied().collect(),
        address,
    ));
    Host { endpoint, sshd }
}

async fn exchange(
    endpoint: &Endpoint,
    network: &Network,
    peer: EndpointId,
    addresses: Vec<SocketAddr>,
) -> Result<Vec<u8>, String> {
    let (mut near, far) = tokio::io::duplex(1 << 16);
    let (read, write) = tokio::io::split(far);
    let request = Dial {
        peer,
        addresses,
        verbose: false,
    };
    let talk = async move {
        // ssh sends its version without waiting for the server's.
        near.write_all(b"SSH-2.0-client\r\n").await.unwrap();
        near.shutdown().await.unwrap();
        let mut answer = Vec::new();
        near.read_to_end(&mut answer).await.unwrap();
        answer
    };
    let (result, answer) = tokio::join!(dial(endpoint, network, request, read, write), talk);
    result.map(|()| answer).map_err(|error| error.to_string())
}

const ANSWER: &[u8] = b"SSH-2.0-test\r\nSSH-2.0-client\r\n";

fn direct() -> Network {
    Network {
        bind: vec![LOOPBACK],
        ..Network::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_allowed_peer_reaches_sshd_directly() {
    let network = direct();
    let client = bind(SecretKey::generate(), &network, vec![]).await.unwrap();
    let host = host(&network, &[client.id()], SecretKey::generate()).await;
    let addresses = host.endpoint.bound_sockets();
    let answer = exchange(&client, &network, host.endpoint.id(), addresses).await;
    assert_eq!(answer.unwrap(), ANSWER);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_is_refused_before_sshd_hears_of_it() {
    let network = direct();
    let stranger = bind(SecretKey::generate(), &network, vec![]).await.unwrap();
    let paired = SecretKey::generate().public();
    let host = host(&network, &[paired], SecretKey::generate()).await;
    let addresses = host.endpoint.bound_sockets();
    let refused = exchange(&stranger, &network, host.endpoint.id(), addresses).await;
    assert_eq!(refused.unwrap_err(), "the computer has not paired this one");
    assert_eq!(host.sshd.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_computer_at_the_address_is_not_the_peer() {
    let network = direct();
    let client = bind(SecretKey::generate(), &network, vec![]).await.unwrap();
    let host = host(&network, &[client.id()], SecretKey::generate()).await;
    let expected = SecretKey::generate().public();
    let addresses = host.endpoint.bound_sockets();
    exchange(&client, &network, expected, addresses)
        .await
        .unwrap_err();
    assert_eq!(host.sshd.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_relay_carries_peers_with_no_direct_path() {
    let (client_key, host_key) = (SecretKey::generate(), SecretKey::generate());
    let allowed = HashSet::from([client_key.public(), host_key.public()]);
    let relay = relay(LOOPBACK, allowed).await.unwrap();
    let network = Network {
        relays: vec![
            format!("http://{}", relay.http_addr().unwrap())
                .parse()
                .unwrap(),
        ],
        relay_only: true,
        ..Network::default()
    };
    let client = bind(client_key, &network, vec![]).await.unwrap();
    let host = host(&network, &[client.id()], host_key).await;
    host.endpoint.online().await;
    let answer = exchange(&client, &network, host.endpoint.id(), vec![]).await;
    assert_eq!(answer.unwrap(), ANSWER);
}
