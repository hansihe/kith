//! Helpers shared by the iroh tests. Loopback only: relays and address
//! lookup are disabled, so endpoints dial the direct addresses in each
//! other's `EndpointAddr`.

// Each test file uses a different subset.
#![allow(dead_code)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{Builder, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional, join};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tunnel_core::iroh_connector::{DUMBPIPE_ALPN, DUMBPIPE_HANDSHAKE};
use tunnel_core::{Auth, IrohConnector, ServerStatus, SocksServer, TargetId};

/// How long a whole test may take. Generous: tests run in parallel, in
/// release builds on a busy machine (`nix flake check`).
pub const TEST_TIMEOUT: Duration = Duration::from_secs(120);

/// Runs a test on a multi-threaded runtime of its own, with an overall
/// timeout so a hang fails with a message instead of stalling the run, and
/// logs on (`RUST_LOG`; shown for failing tests). Shutting the runtime
/// down is bounded too: dropping it would wait for every blocking task.
pub fn run(test: impl Future<Output = ()>) {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init()
        .ok();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::timeout(TEST_TIMEOUT, test)
            .await
            .unwrap_or_else(|_| panic!("test timed out after {TEST_TIMEOUT:?}"))
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
}

pub fn local_builder() -> Builder {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind_addr("127.0.0.1:0")
        .unwrap()
}

pub async fn local_endpoint(alpns: Vec<Vec<u8>>) -> Endpoint {
    local_builder().alpns(alpns).bind().await.unwrap()
}

/// A connector for loopback endpoints with the given master secret.
pub fn connector(master: [u8; 32]) -> IrohConnector {
    IrohConnector::new(master, local_builder)
}

/// Reads until EOF, then replies with "got:" plus what it read.
pub async fn spawn_upstream() -> SocketAddr {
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
pub async fn spawn_dumbpipe_listener(upstream: SocketAddr) -> EndpointAddr {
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

pub async fn spawn_proxy(connector: Arc<IrohConnector>) -> SocketAddr {
    let server = SocksServer::bind("127.0.0.1:0".parse().unwrap(), Auth::None, connector)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(server.serve());
    addr
}

/// No-auth SOCKS handshake plus CONNECT; returns the reply code.
pub async fn socks_connect(proxy: SocketAddr, host: &str) -> (TcpStream, u8) {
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

/// Sends `body` through the proxy to an upstream from [`spawn_upstream`],
/// half-closes, and checks the echo.
pub async fn round_trip(proxy: SocketAddr, host: &str, body: &[u8]) {
    let (mut s, reply) = socks_connect(proxy, host).await;
    assert_eq!(reply, 0x00);
    s.write_all(body).await.unwrap();
    s.shutdown().await.unwrap();
    let mut response = Vec::new();
    s.read_to_end(&mut response).await.unwrap();
    assert_eq!(&response[..4], b"got:");
    assert!(response[4..] == *body, "body corrupted in transit");
}

/// The next published status of `id`, within `within`.
pub async fn next_status(
    events: &mut broadcast::Receiver<(TargetId, ServerStatus)>,
    id: impl Into<TargetId>,
    within: Duration,
) -> ServerStatus {
    let id = id.into();
    tokio::time::timeout(within, async {
        loop {
            let (from, status) = events.recv().await.unwrap();
            if from == id {
                return status;
            }
        }
    })
    .await
    .expect("no state change in time")
}
