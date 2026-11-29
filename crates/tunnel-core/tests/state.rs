//! Connection state, failing fast, crashed servers, retry and remembered
//! direct addresses, against in-process `KithServer`s on loopback.
//!
//! A crash is a server whose tokio runtime is shut down without closing
//! anything: its connections go silent, as when the process is killed.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use iroh::endpoint::{Builder, Connection, QuicTransportConfig, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::test_utils::run_relay_server;
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, SecretKey};
use kith_server::{Hooks, InviteOptions, KithProtocol, KithServer, MemoryStore, proxy_to_tcp};
use tokio::io::AsyncReadExt;
use tokio::sync::broadcast;
use tunnel_core::kith_proto::{ALPN, AddLink, PAIR_ALPN};
use tunnel_core::{
    BoxStream, ConnectionState, Connector, IrohConnector, PathKind, Protocol, ServerStatus,
    TargetId,
};

use common::{local_builder, round_trip, socks_connect, spawn_proxy, spawn_upstream};

/// Counts connections the server's app was asked about: one per `kith/0`
/// connection, and one per pairing.
#[derive(Default)]
struct Seen(Mutex<usize>);

impl Seen {
    fn count(&self) -> usize {
        *self.0.lock().unwrap()
    }
}

#[async_trait]
impl Hooks for Seen {
    async fn authorize(&self, _client: EndpointId) -> Option<bool> {
        *self.0.lock().unwrap() += 1;
        None
    }
}

/// A paired-mode server with its own runtime, so it can crash.
struct Server {
    runtime: Option<tokio::runtime::Runtime>,
    key: SecretKey,
    store: Arc<MemoryStore>,
    seen: Arc<Seen>,
    upstream: SocketAddr,
    server: KithServer,
    addr: EndpointAddr,
}

impl Server {
    async fn start() -> Self {
        let upstream = spawn_upstream().await;
        Self::run(
            SecretKey::generate(),
            Arc::default(),
            Arc::default(),
            upstream,
            "127.0.0.1:0".parse().unwrap(),
        )
        .await
    }

    async fn run(
        key: SecretKey,
        store: Arc<MemoryStore>,
        seen: Arc<Seen>,
        upstream: SocketAddr,
        bind_addr: SocketAddr,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (k, st, se) = (key.clone(), store.clone(), seen.clone());
        let (server, addr) = runtime
            .spawn(async move {
                let endpoint = bind_retrying(&k, bind_addr).await;
                let addr = endpoint.addr();
                let server = KithServer::with_hooks(st, se);
                tokio::spawn(proxy_to_tcp(server.listener().unwrap(), upstream));
                let router = server.register(Router::builder(endpoint)).spawn();
                // Lives as long as the runtime.
                tokio::spawn(async move {
                    let _router = router;
                    std::future::pending::<()>().await
                });
                (server, addr)
            })
            .await
            .unwrap();
        Self {
            runtime: Some(runtime),
            key,
            store,
            seen,
            upstream,
            server,
            addr,
        }
    }

    /// Stops everything at once: nothing is closed, peers hear nothing.
    /// Returns once the server is gone, sockets included.
    fn crash(&mut self) {
        let runtime = self.runtime.take().unwrap();
        tokio::task::block_in_place(|| runtime.shutdown_timeout(Duration::from_secs(5)));
    }

    /// Starts again after a crash: same key, store and port.
    async fn restart(self) -> Self {
        let port = *self.addr.ip_addrs().next().expect("a direct address");
        let (key, store, seen) = (self.key.clone(), self.store.clone(), self.seen.clone());
        Self::run(key, store, seen, self.upstream, port).await
    }

    async fn invite_link(&self) -> AddLink {
        let token = self
            .server
            .create_invite(InviteOptions::default())
            .await
            .unwrap();
        AddLink::new(self.addr.clone(), Some(token))
    }

    fn id(&self) -> EndpointId {
        self.addr.id
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Binds, waiting for the port of a crashed server to be released.
async fn bind_retrying(key: &SecretKey, addr: SocketAddr) -> Endpoint {
    for _ in 0..100 {
        let builder = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .bind_addr(addr)
            .unwrap()
            .secret_key(key.clone());
        match builder.bind().await {
            Ok(endpoint) => return endpoint,
            Err(e) => {
                tracing::debug!("{addr} not free yet: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    panic!("could not bind {addr}");
}

/// Endpoints that send keep-alives every 200 ms, so a short silence
/// timeout doesn't take idle connections for dead ones.
fn chatty_builder() -> Builder {
    let transport = QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_millis(200))
        .default_path_keep_alive_interval(Duration::from_millis(200))
        .build();
    local_builder().transport_config(transport)
}

/// A connector with short timeouts, for tests that wait for them.
fn quick_connector(master: [u8; 32]) -> IrohConnector {
    IrohConnector::new(master, chatty_builder)
        .dial_timeout(Duration::from_secs(1))
        .silence_timeout(Duration::from_secs(1))
        .redial_backoff(Duration::from_millis(200), Duration::from_secs(1))
}

/// The next published state of `id`, within `within`.
async fn next_state(
    events: &mut broadcast::Receiver<(TargetId, ServerStatus)>,
    id: impl Into<TargetId>,
    within: Duration,
) -> ConnectionState {
    common::next_status(events, id, within).await.state
}

fn kind(state: &ConnectionState) -> &'static str {
    match state {
        ConnectionState::Idle => "idle",
        ConnectionState::Connecting => "connecting",
        ConnectionState::Connected {
            path: PathKind::Direct,
            ..
        } => "direct",
        ConnectionState::Connected {
            path: PathKind::Relay,
            ..
        } => "relay",
        ConnectionState::Unreachable { .. } => "unreachable",
        ConnectionState::NotPaired { .. } => "not_paired",
    }
}

#[test]
fn crash_unreachable_fail_fast_and_restart() {
    common::run(async {
        let t = Server::start().await;
        let connector = Arc::new(quick_connector(rand::random()));
        let mut events = connector.subscribe();
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let id = t.id();
        assert_eq!(connector.status(id).unwrap().state, ConnectionState::Idle);
        assert!(
            connector.status(id).unwrap().last_connected.is_some(),
            "paired"
        );
        let proxy = spawn_proxy(connector.clone()).await;

        round_trip(proxy, &host, b"before").await;
        let wait = Duration::from_secs(5);
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "connecting");
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "direct");

        // Idle but alive: keep-alives keep it connected.
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(kind(&connector.status(id).unwrap().state), "direct");

        let mut t = t;
        t.crash();
        let crashed = Instant::now();
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "connecting");
        let noticed = crashed.elapsed();
        let state = next_state(&mut events, id, wait).await;
        assert_eq!(kind(&state), "unreachable", "{state:?}");
        println!(
            "crash noticed after {} ms, unreachable after {} ms",
            noticed.as_millis(),
            crashed.elapsed().as_millis()
        );
        // Silence timeout 1 s, checked every second.
        assert!(noticed < Duration::from_millis(2500), "{noticed:?}");

        // Known unreachable: CONNECTs fail at once, without dialling.
        for _ in 0..3 {
            let started = Instant::now();
            let (_, reply) = socks_connect(proxy, &host).await;
            let took = started.elapsed();
            assert_eq!(reply, 0x04);
            // Well under the dial timeout (1 s), even on a busy machine.
            assert!(took < Duration::from_millis(500), "took {took:?}");
            println!("CONNECT to an unreachable server: {} ms", took.as_millis());
        }

        // Back with the same key: the background dialler finds it.
        let t = t.restart().await;
        let state = next_state(&mut events, id, Duration::from_secs(5)).await;
        assert_eq!(kind(&state), "direct", "{state:?}");
        round_trip(proxy, &host, b"after").await;
        drop(t);
    });
}

#[test]
fn a_lost_connection_counts_as_unreachable_before_the_dial_times_out() {
    common::run(async {
        let t = Server::start().await;
        // A dial timeout far longer than the lost timeout: the state
        // changes while the dial still goes on.
        let connector = Arc::new(
            IrohConnector::new(rand::random(), chatty_builder)
                .dial_timeout(Duration::from_secs(20))
                .lost_timeout(Duration::from_secs(1))
                .silence_timeout(Duration::from_secs(1))
                .redial_backoff(Duration::from_millis(200), Duration::from_secs(1)),
        );
        let mut events = connector.subscribe();
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let host_for_waiting = host.clone();
        let id = t.id();
        let proxy = spawn_proxy(connector.clone()).await;
        round_trip(proxy, &host, b"before").await;
        let wait = Duration::from_secs(5);
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "connecting");
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "direct");

        let mut t = t;
        t.crash();
        let crashed = Instant::now();
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "connecting");
        // A CONNECT while dialling again waits for the dial, but only until
        // the server counts as unreachable, not for the whole dial timeout.
        let waiting = tokio::spawn(async move {
            let started = Instant::now();
            let (_, reply) = socks_connect(proxy, &host_for_waiting).await;
            (reply, started.elapsed())
        });
        let state = next_state(&mut events, id, wait).await;
        assert_eq!(kind(&state), "unreachable", "{state:?}");
        let took = crashed.elapsed();
        println!("unreachable {} ms after the crash", took.as_millis());
        let (reply, waited) = waiting.await.unwrap();
        assert_eq!(reply, 0x04);
        println!(
            "a CONNECT while dialling again failed after {} ms",
            waited.as_millis()
        );
        assert!(waited < Duration::from_millis(2500), "{waited:?}");
        // Silence (1 s, checked every second) and the lost timeout (1 s).
        assert!(took < Duration::from_millis(4000), "{took:?}");

        // CONNECTs fail at once, though the dial hasn't given up.
        let started = Instant::now();
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "{:?}",
            started.elapsed()
        );

        // Back: the dial still going on, or the dialler after it, finds it.
        let t = t.restart().await;
        let state = next_state(&mut events, id, Duration::from_secs(25)).await;
        assert_eq!(kind(&state), "direct", "{state:?}");
        round_trip(proxy, &host, b"after").await;
        drop(t);
    });
}

#[test]
fn not_paired_is_cached_until_retry_or_pairing() {
    common::run(async {
        let t = Server::start().await;
        let connector = Arc::new(quick_connector(rand::random()));
        let host = connector.add(t.addr.clone(), Protocol::Paired);
        let proxy = spawn_proxy(connector.clone()).await;

        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x02);
        assert_eq!(t.seen.count(), 1);
        let state = connector.status(t.id()).unwrap().state;
        assert_eq!(kind(&state), "not_paired");

        // Cached: no new dial.
        for _ in 0..3 {
            let started = Instant::now();
            let (_, reply) = socks_connect(proxy, &host).await;
            assert_eq!(reply, 0x02);
            // Well under the dial timeout (1 s), even on a busy machine.
            assert!(started.elapsed() < Duration::from_millis(500));
        }
        assert_eq!(t.seen.count(), 1, "no dial while cached");

        // Retry asks the server again.
        let status = connector.retry(t.id()).await.unwrap();
        assert_eq!(kind(&status.state), "not_paired");
        assert_eq!(t.seen.count(), 2);

        // Pairing clears it.
        connector.add_link(&t.invite_link().await).await.unwrap();
        assert_eq!(
            connector.status(t.id()).unwrap().state,
            ConnectionState::Idle
        );
        round_trip(proxy, &host, b"paired now").await;
        assert_eq!(kind(&connector.status(t.id()).unwrap().state), "direct");
    });
}

#[test]
fn retry_and_network_change_dial_at_once() {
    common::run(async {
        let t = Server::start().await;
        // The background dialler would wait a minute.
        let connector = Arc::new(
            IrohConnector::new(rand::random(), chatty_builder)
                .dial_timeout(Duration::from_millis(500))
                .silence_timeout(Duration::from_secs(1))
                .redial_backoff(Duration::from_secs(60), Duration::from_secs(60)),
        );
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let id = t.id();
        let proxy = spawn_proxy(connector.clone()).await;
        round_trip(proxy, &host, b"before").await;

        let mut t = t;
        t.crash();
        let mut events = connector.subscribe();
        let wait = Duration::from_secs(5);
        loop {
            if kind(&next_state(&mut events, id, wait).await) == "unreachable" {
                break;
            }
        }
        let status = connector.retry(id).await.unwrap();
        assert_eq!(kind(&status.state), "unreachable");

        // Retry: dials now and returns once connected.
        let t = t.restart().await;
        let started = Instant::now();
        let status = connector.retry(id).await.unwrap();
        assert_eq!(kind(&status.state), "direct", "{status:?}");
        assert!(status.last_connected.is_some());
        println!("retry connected in {} ms", started.elapsed().as_millis());
        round_trip(proxy, &host, b"after retry").await;

        // A network change dials an unreachable server at once too.
        let mut t = t;
        t.crash();
        loop {
            if kind(&next_state(&mut events, id, wait).await) == "unreachable" {
                break;
            }
        }
        let _t = t.restart().await;
        assert_eq!(connector.network_change().await, 1);
        let state = next_state(&mut events, id, Duration::from_secs(2)).await;
        assert_eq!(kind(&state), "direct", "{state:?}");
        round_trip(proxy, &host, b"after network change").await;
    });
}

/// Endpoints with a local relay and nothing else to find each other by.
/// IPv4 loopback only: a cold dial to the host's global IPv6 address may
/// be dropped by its firewall, which only lets hole-punched paths through.
fn relay_builder(relays: &RelayMap) -> Builder {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(relays.clone()))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
}

#[test]
fn remembered_addresses_make_the_first_dial_direct() {
    common::run(async {
        let (relays, relay_url, relay) = run_relay_server().await.unwrap();
        let server_endpoint = relay_builder(&relays).bind().await.unwrap();
        server_endpoint.online().await;
        let upstream = spawn_upstream().await;
        let server = KithServer::new(MemoryStore::new());
        tokio::spawn(proxy_to_tcp(server.listener().unwrap(), upstream));
        let _router = server
            .register(Router::builder(server_endpoint.clone()))
            .spawn();
        // A short link: the id and the relay, no direct addresses.
        let short = EndpointAddr::new(server_endpoint.id()).with_relay_url(relay_url);
        let id = short.id;
        let token = server
            .create_invite(InviteOptions::default())
            .await
            .unwrap();

        let dir = std::env::temp_dir().join(format!("kith-state-{}", rand::random::<u64>()));
        let master = rand::random();
        let phone = |dir: Option<&std::path::Path>| {
            let relays = relays.clone();
            let connector = IrohConnector::new(master, move || relay_builder(&relays))
                .dial_timeout(Duration::from_secs(2));
            Arc::new(match dir {
                Some(dir) => connector.storage_dir(dir).unwrap(),
                None => connector,
            })
        };

        // First run: in through the relay, then direct; the address is kept.
        let first = phone(Some(&dir));
        let host = first
            .add_link(&AddLink::new(short.clone(), Some(token)))
            .await
            .unwrap();
        let proxy = spawn_proxy(first.clone()).await;
        round_trip(proxy, &host, b"first run").await;
        let file = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(file) = std::fs::read_to_string(dir.join("direct-addrs")) {
                    return file;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("went direct and remembered it");
        assert_eq!(kind(&first.status(id).unwrap().state), "direct");
        first.close().await;
        let server_addrs: Vec<String> = server_endpoint
            .addr()
            .ip_addrs()
            .map(|a| a.to_string())
            .collect();
        assert!(file.contains(&id.to_z32()), "{file}");
        assert!(
            server_addrs.iter().any(|a| file.contains(a.as_str())),
            "{file} has none of {server_addrs:?}"
        );

        // A restart with the same storage, and the relay gone (on loopback it
        // can win the race against the direct path, so this keeps the test
        // deterministic): only the remembered address can reach the server.
        relay.shutdown().await.unwrap();
        let with = phone(Some(&dir));
        let mut events = with.subscribe();
        let host = with.add(short.clone(), Protocol::Paired);
        let proxy = spawn_proxy(with.clone()).await;
        let started = Instant::now();
        round_trip(proxy, &host, b"restarted").await;
        println!(
            "remembered: first request {} ms",
            started.elapsed().as_millis()
        );
        let wait = Duration::from_secs(5);
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "connecting");
        assert_eq!(kind(&next_state(&mut events, id, wait).await), "direct");
        with.close().await;

        let without = phone(None);
        let host = without.add(short.clone(), Protocol::Paired);
        let proxy = spawn_proxy(without.clone()).await;
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04, "the short link alone needs the relay");

        // Removing the server forgets its addresses.
        with.remove(id);
        let file = std::fs::read_to_string(dir.join("direct-addrs")).unwrap();
        assert!(!file.contains(&id.to_z32()), "{file}");
        std::fs::remove_dir_all(&dir).ok();
        server_endpoint.close().await;
    });
}

#[test]
fn a_new_stream_on_a_dead_connection_fails_within_seconds() {
    common::run(async {
        use tokio::io::AsyncReadExt;

        let t = Server::start().await;
        // Default keep-alives (5 s) and silence timeout (8 s): only the new
        // stream's missing acknowledgement can give the crash away this soon.
        let connector =
            Arc::new(common::connector(rand::random()).dial_timeout(Duration::from_secs(1)));
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let id = t.id();
        let proxy = spawn_proxy(connector.clone()).await;
        round_trip(proxy, &host, b"before").await;

        let mut t = t;
        t.crash();
        let mut events = connector.subscribe();
        // Packets the server sent before it died (its delayed ACKs, 25 ms)
        // may still be on their way, and one that arrives after the new
        // stream's header would count as the answer to it.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let opened = Instant::now();
        // The cached connection still looks fine, so the CONNECT succeeds...
        let (mut stream, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x00);
        // ...but the stream ends once the server fails to acknowledge it.
        let mut buf = [0; 16];
        let read = tokio::time::timeout(Duration::from_secs(6), stream.read(&mut buf)).await;
        assert!(matches!(read, Ok(Ok(0) | Err(_))), "{read:?}");
        let ended = opened.elapsed();
        assert_eq!(
            kind(&next_state(&mut events, id, Duration::from_secs(1)).await),
            "connecting"
        );
        let state = next_state(&mut events, id, Duration::from_secs(3)).await;
        assert_eq!(kind(&state), "unreachable", "{state:?}");
        println!(
            "stream on a dead connection ended after {} ms",
            ended.as_millis()
        );
        assert!(ended < Duration::from_secs(5), "{ended:?}");
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04);
    });
}

/// The first status of `id` that isn't connected on the connection of
/// `generation`.
async fn next_change(
    events: &mut broadcast::Receiver<(TargetId, ServerStatus)>,
    id: impl Into<TargetId>,
    generation: u64,
) -> ServerStatus {
    let id = id.into();
    loop {
        let status = common::next_status(events, id, Duration::from_secs(10)).await;
        // Path changes on the same connection don't count.
        if !matches!(status.state, ConnectionState::Connected { .. })
            || status.generation != generation
        {
            return status;
        }
    }
}

/// Opens a stream to `host` (the upstream waits for the end of input, so
/// it stays open).
async fn open(connector: &IrohConnector, host: &str) -> BoxStream {
    connector.connect(host, 80).await.unwrap()
}

/// Checks that `stream` has failed already, without waiting.
async fn assert_failed(stream: &mut BoxStream) {
    let mut buf = [0; 16];
    // Polled once: Ready only if it has failed already.
    let read = tokio::time::timeout(Duration::ZERO, stream.read(&mut buf)).await;
    assert!(matches!(read, Ok(Err(_))), "stream still open: {read:?}");
}

#[test]
fn streams_have_failed_once_the_state_or_generation_changes() {
    common::run(async {
        let t = Server::start().await;
        let id = t.id();
        let connector = Arc::new(quick_connector(rand::random()));
        let host = connector.add_link(&t.invite_link().await).await.unwrap();

        // The server crashes: the connection goes silent and is closed.
        let mut stream = open(&connector, &host).await;
        assert_eq!(connector.status(id).unwrap().generation, 1);
        let mut events = connector.subscribe();
        let mut t = t;
        t.crash();
        let status = next_change(&mut events, id, 1).await;
        assert_eq!(kind(&status.state), "connecting", "{status:?}");
        assert_failed(&mut stream).await;

        // Back, on a new connection; then the connector is closed.
        let t = t.restart().await;
        loop {
            let status = common::next_status(&mut events, id, Duration::from_secs(5)).await;
            if kind(&status.state) == "direct" {
                assert_eq!(status.generation, 2);
                break;
            }
        }
        let mut stream = open(&connector, &host).await;
        let mut events = connector.subscribe();
        let close = tokio::spawn({
            let connector = connector.clone();
            async move { connector.close().await }
        });
        let status = next_change(&mut events, id, 2).await;
        assert_eq!(kind(&status.state), "idle", "{status:?}");
        assert_failed(&mut stream).await;
        close.await.unwrap();

        // Used again, and the server removes the phone.
        let mut stream = open(&connector, &host).await;
        assert_eq!(connector.status(id).unwrap().generation, 3);
        let mut events = connector.subscribe();
        assert!(
            t.server
                .remove_client(connector.client_id(id))
                .await
                .unwrap()
        );
        let status = next_change(&mut events, id, 3).await;
        assert_eq!(kind(&status.state), "not_paired", "{status:?}");
        assert_failed(&mut stream).await;
    });
}

/// A UDP socket that never answers: every dial to it sends it packets.
struct Silent(tokio::net::UdpSocket);

impl Silent {
    async fn bind() -> Self {
        Self(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    fn addr(&self) -> EndpointAddr {
        EndpointAddr::new(SecretKey::generate().public()).with_ip_addr(self.0.local_addr().unwrap())
    }

    /// Whether anything new arrives within `within`. What arrived
    /// before is ignored.
    async fn dialled_within(&self, within: Duration) -> bool {
        let mut buf = [0; 2048];
        while self.0.try_recv(&mut buf).is_ok() {}
        tokio::time::timeout(within, self.0.recv(&mut buf))
            .await
            .is_ok()
    }
}

#[test]
fn close_stops_dialling_in_the_background() {
    common::run(async {
        let silent = Silent::bind().await;
        let connector = Arc::new(
            IrohConnector::new(rand::random(), local_builder)
                .dial_timeout(Duration::from_millis(200))
                .redial_backoff(Duration::from_millis(100), Duration::from_millis(200)),
        );
        let host = connector.add(silent.addr(), Protocol::Paired);
        let proxy = spawn_proxy(connector.clone()).await;
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04);

        // Unreachable, so dialled again in the background...
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(silent.dialled_within(Duration::from_secs(2)).await);
        // ...but not after closing.
        connector.close().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!silent.dialled_within(Duration::from_secs(1)).await);
    });
}

#[test]
fn a_probe_that_is_dropped_closes_its_endpoint() {
    common::run(async {
        let silent = Silent::bind().await;
        // The default dial timeout (15 s): iroh resends its first packet
        // after about a second, then backs off.
        let connector = common::connector(rand::random());
        let probe =
            tokio::time::timeout(Duration::from_millis(300), connector.probe(silent.addr()));
        assert!(probe.await.is_err(), "should still be dialling");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!silent.dialled_within(Duration::from_secs(2)).await);
    });
}

/// Lets every connection in, and closes it 100 ms later.
#[derive(Debug, Clone)]
struct DropSoon(KithProtocol);

impl ProtocolHandler for DropSoon {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let conn = connection.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.close(0u8.into(), b"bye");
        });
        self.0.accept(connection).await
    }
}

#[test]
fn a_server_that_keeps_dropping_the_phone_is_dialled_with_backoff() {
    common::run(async {
        let seen = Arc::new(Seen::default());
        let server = KithServer::with_hooks(MemoryStore::new(), seen.clone());
        tokio::spawn(proxy_to_tcp(
            server.listener().unwrap(),
            spawn_upstream().await,
        ));
        let endpoint = local_builder().bind().await.unwrap();
        let addr = endpoint.addr();
        let router = Router::builder(endpoint)
            .accept(ALPN, DropSoon(server.protocol()))
            .accept(PAIR_ALPN, server.pair_protocol())
            .spawn();
        let token = server
            .create_invite(InviteOptions::default())
            .await
            .unwrap();
        let connector = Arc::new(
            IrohConnector::new(rand::random(), local_builder)
                .redial_backoff(Duration::from_millis(200), Duration::from_secs(1)),
        );
        let host = connector
            .add_link(&AddLink::new(addr.clone(), Some(token)))
            .await
            .unwrap();
        let mut events = connector.subscribe();
        let before = seen.count();
        let started = Instant::now();
        let proxy = spawn_proxy(connector.clone()).await;
        socks_connect(proxy, &host).await;

        // Dialled again at once after the first drop, then it counts as
        // unreachable.
        loop {
            let state = next_state(&mut events, addr.id, Duration::from_secs(5)).await;
            if kind(&state) == "unreachable" {
                println!("{state:?}");
                break;
            }
        }
        tokio::time::sleep(Duration::from_secs(3).saturating_sub(started.elapsed())).await;
        // Without backoff: one every 100 ms or so. With it: two at once,
        // then after 0.2, 0.4, 0.8, 1 s...
        let connections = seen.count() - before;
        println!("{connections} connections in 3 s");
        assert!((3..=8).contains(&connections), "{connections}");
        router.shutdown().await.unwrap();
    });
}
