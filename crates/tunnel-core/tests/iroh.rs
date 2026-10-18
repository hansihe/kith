//! SOCKS → iroh → TCP, against an in-process listener that speaks dumbpipe's
//! protocol. Loopback only: relays and address lookup are disabled, so the
//! client dials the direct addresses in the server's `EndpointAddr`.
//!
//! Compatibility with the real `dumbpipe listen-tcp` is covered by
//! `spike/check.py --iroh`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional, join};
use tokio::net::{TcpListener, TcpStream};
use tunnel_core::iroh_connector::{DUMBPIPE_ALPN, DUMBPIPE_HANDSHAKE};
use tunnel_core::{IrohConnector, Protocol, SocksServer, host_for, id_from_host};

async fn local_endpoint(alpns: Vec<Vec<u8>>) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .alpns(alpns)
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// Reads until EOF, then replies with "got:" plus what it read.
async fn spawn_upstream() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                s.read_to_end(&mut buf).await.unwrap();
                s.write_all(b"got:").await.unwrap();
                s.write_all(&buf).await.unwrap();
                s.shutdown().await.unwrap();
            });
        }
    });
    addr
}

/// Behaves like `dumbpipe listen-tcp --host <upstream>`: one stream per
/// connection, handshake first, then raw bytes.
async fn spawn_dumbpipe_listener(upstream: SocketAddr) -> EndpointAddr {
    let endpoint = local_endpoint(vec![DUMBPIPE_ALPN.to_vec()]).await;
    let addr = endpoint.addr();
    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            tokio::spawn(async move {
                let conn = incoming.accept().unwrap().await.unwrap();
                let (send, mut recv) = conn.accept_bi().await.unwrap();
                let mut hello = [0; DUMBPIPE_HANDSHAKE.len()];
                recv.read_exact(&mut hello).await.unwrap();
                assert_eq!(hello, DUMBPIPE_HANDSHAKE);

                let mut tcp = TcpStream::connect(upstream).await.unwrap();
                let mut stream = join(recv, send);
                copy_bidirectional(&mut stream, &mut tcp).await.unwrap();
                let (_, send) = stream.into_inner();
                send.stopped().await.ok();
            });
        }
    });
    addr
}

async fn spawn_proxy(connector: Arc<IrohConnector>) -> SocketAddr {
    let server = SocksServer::bind("127.0.0.1:0".parse().unwrap(), None, connector)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(server.serve());
    addr
}

/// No-auth SOCKS handshake plus CONNECT; returns the reply code.
async fn socks_connect(proxy: SocketAddr, host: &str) -> (TcpStream, u8) {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut method = [0; 2];
    s.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x00]);

    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&80u16.to_be_bytes());
    s.write_all(&req).await.unwrap();
    let mut reply = [0; 10];
    s.read_exact(&mut reply).await.unwrap();
    (s, reply[1])
}

async fn round_trip(proxy: SocketAddr, host: &str, body: &[u8]) {
    let (mut s, reply) = socks_connect(proxy, host).await;
    assert_eq!(reply, 0x00);
    s.write_all(body).await.unwrap();
    s.shutdown().await.unwrap();
    let mut response = Vec::new();
    s.read_to_end(&mut response).await.unwrap();
    assert_eq!(&response[..4], b"got:");
    assert!(response[4..] == *body, "body corrupted in transit");
}

#[test]
fn hostname_round_trips() {
    let id = SecretKey::generate().public();
    let host = host_for(id);
    assert_eq!(host.len(), 52 + ".iroh".len());
    assert_eq!(id_from_host(&host), Some(id));
    assert_eq!(id_from_host(&format!("{}.", host.to_uppercase())), Some(id));
    assert_eq!(id_from_host("myapp.iroh"), None);
    assert_eq!(id_from_host(&host.replace(".iroh", ".com")), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn dumbpipe_round_trip_with_half_close() {
    let server = spawn_dumbpipe_listener(spawn_upstream().await).await;
    let connector = Arc::new(IrohConnector::new(local_endpoint(vec![]).await));
    let host = connector.add(server, Protocol::Dumbpipe);
    let proxy = spawn_proxy(connector).await;

    let body: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
    round_trip(proxy, &host, &body).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_connections_each_get_a_stream() {
    let server = spawn_dumbpipe_listener(spawn_upstream().await).await;
    let connector = Arc::new(IrohConnector::new(local_endpoint(vec![]).await));
    let host = connector.add(server, Protocol::Dumbpipe);
    let proxy = spawn_proxy(connector).await;

    // Roughly what a browser does when loading a page.
    let tasks: Vec<_> = (0..8u8)
        .map(|i| {
            let host = host.clone();
            tokio::spawn(async move { round_trip(proxy, &host, &vec![i; 100_000]).await })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unregistered_endpoint_is_unreachable() {
    let connector = Arc::new(IrohConnector::new(local_endpoint(vec![]).await));
    let proxy = spawn_proxy(connector).await;

    // A valid endpoint hostname, but nobody added it.
    let host = host_for(SecretKey::generate().public());
    let (_, reply) = socks_connect(proxy, &host).await;
    assert_eq!(reply, 0x04);
}

#[tokio::test(flavor = "multi_thread")]
async fn endpoint_without_addresses_fails_fast() {
    let connector = Arc::new(IrohConnector::new(local_endpoint(vec![]).await));
    // Registered, but no addresses and no address lookup to find any.
    let host = connector.add(SecretKey::generate().public(), Protocol::Dumbpipe);
    let proxy = spawn_proxy(connector).await;

    let (_, reply) = tokio::time::timeout(Duration::from_secs(5), socks_connect(proxy, &host))
        .await
        .expect("should fail without waiting for the CONNECT timeout");
    assert_eq!(reply, 0x04);
}
