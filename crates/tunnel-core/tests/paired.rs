//! SOCKS → iroh (paired mode) → TCP, against an in-process `KithServer`
//! forwarding to a TCP upstream, as `tunnel serve` does.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use iroh::endpoint::presets;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use kith_server::{Hooks, InviteOptions, KithServer, MemoryStore, Store, proxy_to_tcp};
use tunnel_core::kith_proto::AddLink;
use tunnel_core::{IrohConnector, Probe, Protocol};

use common::{
    connector, round_trip, socks_connect, spawn_dumbpipe_listener, spawn_proxy, spawn_upstream,
};

/// Records who connects. `authorize` runs once per connection on
/// `kith/0` (and once per pairing attempt); it leaves the decision to the
/// store.
#[derive(Default)]
struct Seen {
    ids: Mutex<Vec<EndpointId>>,
}

impl Seen {
    fn count(&self) -> usize {
        self.ids.lock().unwrap().len()
    }
}

#[async_trait]
impl Hooks for Seen {
    async fn authorize(&self, client: EndpointId) -> Option<bool> {
        self.ids.lock().unwrap().push(client);
        None
    }
}

struct TestServer {
    key: SecretKey,
    store: Arc<MemoryStore>,
    seen: Arc<Seen>,
    upstream: SocketAddr,
    server: KithServer,
    router: Router,
    addr: EndpointAddr,
}

impl TestServer {
    async fn start() -> Self {
        let key = SecretKey::generate();
        let endpoint = bind(&key, "127.0.0.1:0".parse().unwrap()).await.unwrap();
        let upstream = spawn_upstream().await;
        Self::serve(endpoint, key, Arc::default(), Arc::default(), upstream)
    }

    fn serve(
        endpoint: Endpoint,
        key: SecretKey,
        store: Arc<MemoryStore>,
        seen: Arc<Seen>,
        upstream: SocketAddr,
    ) -> Self {
        let addr = endpoint.addr();
        let server = KithServer::with_hooks(store.clone(), seen.clone());
        tokio::spawn(proxy_to_tcp(server.listener(), upstream));
        let router = server.register(Router::builder(endpoint)).spawn();
        Self {
            key,
            store,
            seen,
            upstream,
            server,
            router,
            addr,
        }
    }

    /// Shuts the server down and starts it again with the same key, store
    /// and port, as a restarted `tunnel serve` would be.
    async fn restart(self) -> Self {
        let port = *self.addr.ip_addrs().next().expect("a direct address");
        self.router.shutdown().await.unwrap();
        drop(self.router);
        drop(self.server);
        let mut attempts = 0;
        let endpoint = loop {
            // The old socket closes once the last endpoint clone is gone.
            match bind(&self.key, port).await {
                Ok(endpoint) => break endpoint,
                Err(e) if attempts < 50 => {
                    attempts += 1;
                    tracing::debug!("{port} not free yet: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("could not rebind {port}: {e}"),
            }
        };
        Self::serve(endpoint, self.key, self.store, self.seen, self.upstream)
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

async fn bind(key: &SecretKey, addr: SocketAddr) -> anyhow::Result<Endpoint> {
    let builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind_addr(addr)?
        .secret_key(key.clone());
    Ok(builder.bind().await?)
}

fn body(len: u32) -> Vec<u8> {
    (0..len).map(|i| i as u8).collect()
}

/// A paired connector behind a SOCKS proxy.
async fn paired(t: &TestServer) -> (Arc<IrohConnector>, SocketAddr, String) {
    let connector = Arc::new(connector(rand::random()));
    let host = connector.add_link(&t.invite_link().await).await.unwrap();
    assert_eq!(connector.protocol(t.id()), Some(Protocol::Paired));
    let proxy = spawn_proxy(connector.clone()).await;
    (connector, proxy, host)
}

/// CONNECTs until the reply isn't success, for changes that reach the
/// phone asynchronously (a close frame in flight).
async fn reply_once_settled(proxy: SocketAddr, host: &str) -> u8 {
    for _ in 0..50 {
        let (_, reply) = socks_connect(proxy, host).await;
        if reply != 0x00 {
            return reply;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    0x00
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_round_trip_with_half_close() {
    let t = TestServer::start().await;
    let (_connector, proxy, host) = paired(&t).await;
    round_trip(proxy, &host, &body(1_000_000)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn many_socks_connections_share_one_kith_connection() {
    let t = TestServer::start().await;
    let (_connector, proxy, host) = paired(&t).await;
    // Pairing asked the hook once.
    let before = t.seen.count();

    let concurrent = |n: u32| {
        let host = host.clone();
        async move {
            let tasks: Vec<_> = (0..n)
                .map(|i| {
                    let host = host.clone();
                    tokio::spawn(async move { round_trip(proxy, &host, &body(10_000 + i)).await })
                })
                .collect();
            for task in tasks {
                task.await.unwrap();
            }
        }
    };
    // First a burst with nothing cached: they must share one dial.
    concurrent(10).await;
    for i in 0..5 {
        round_trip(proxy, &host, &body(1000 * i)).await;
    }
    concurrent(5).await;
    assert_eq!(t.seen.count() - before, 1, "expected one kith connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn unpaired_and_removed_phones_are_not_allowed() {
    let t = TestServer::start().await;

    // Never paired, registered explicitly or found by Auto.
    for protocol in [Protocol::Paired, Protocol::Auto] {
        let connector = Arc::new(connector(rand::random()));
        let host = connector.add(t.addr.clone(), protocol);
        let proxy = spawn_proxy(connector).await;
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x02, "{protocol:?}");
    }

    // Removed while connected.
    let (connector, proxy, host) = paired(&t).await;
    round_trip(proxy, &host, b"before").await;
    let id = connector.client_id(t.id());
    assert!(t.server.remove_client(id).await.unwrap());
    assert_eq!(reply_once_settled(proxy, &host).await, 0x02);
}

#[tokio::test(flavor = "multi_thread")]
async fn server_restart_reconnects_transparently() {
    let t = TestServer::start().await;
    let (_connector, proxy, host) = paired(&t).await;
    round_trip(proxy, &host, b"before").await;
    let before = t.seen.count();

    let t = t.restart().await;
    round_trip(proxy, &host, b"after").await;
    round_trip(proxy, &host, b"again").await;
    assert_eq!(t.seen.count() - before, 1, "expected one new connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_picks_what_the_server_speaks() {
    // Open mode: a dumbpipe-only listener.
    let dumbpipe = spawn_dumbpipe_listener(spawn_upstream().await).await;
    let id = dumbpipe.id;
    let connector = Arc::new(connector(rand::random()));
    let host = connector.add(dumbpipe, Protocol::Auto);
    assert_eq!(connector.protocol(id), Some(Protocol::Auto));
    let proxy = spawn_proxy(connector.clone()).await;
    // Concurrent first uses: one gets the probe's connection, the others
    // dial their own (dumbpipe takes one stream per connection).
    let tasks: Vec<_> = (0..5u8)
        .map(|i| {
            let host = host.clone();
            tokio::spawn(async move { round_trip(proxy, &host, &vec![i; 50_000]).await })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(connector.protocol(id), Some(Protocol::Dumbpipe));
    round_trip(proxy, &host, b"learned").await;

    // Paired mode: a link without invite, from a phone that paired before.
    let t = TestServer::start().await;
    let master = rand::random();
    let first = common::connector(master);
    first.add_link(&t.invite_link().await).await.unwrap();
    first.close().await;

    let connector = Arc::new(common::connector(master));
    let link = AddLink::new(t.addr.clone(), None);
    let host = connector.add_link(&link).await.unwrap();
    assert_eq!(connector.protocol(t.id()), Some(Protocol::Auto));
    let proxy = spawn_proxy(connector.clone()).await;
    let before = t.seen.count();
    for i in 0..3 {
        round_trip(proxy, &host, &body(1000 * i)).await;
    }
    assert_eq!(connector.protocol(t.id()), Some(Protocol::Paired));
    assert_eq!(t.seen.count() - before, 1, "Auto keeps the kith connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn identity_is_per_server_and_stable() {
    let (a, b) = tokio::join!(TestServer::start(), TestServer::start());
    let master = rand::random();
    let first = common::connector(master);
    for t in [&a, &b] {
        first.add_link(&t.invite_link().await).await.unwrap();
    }
    first.close().await;

    let ids = |t: &TestServer| {
        let store = t.store.clone();
        async move {
            let clients = store.list_clients().await.unwrap();
            clients.into_iter().map(|c| c.id).collect::<Vec<_>>()
        }
    };
    let (ids_a, ids_b) = (ids(&a).await, ids(&b).await);
    assert_eq!(ids_a, [first.client_id(a.id())]);
    assert_eq!(ids_b, [first.client_id(b.id())]);
    assert_ne!(ids_a, ids_b);

    // A new connector with the same master secret is still paired with
    // both, without pairing again.
    let connector = Arc::new(common::connector(master));
    let hosts: Vec<_> = [&a, &b]
        .iter()
        .map(|t| connector.add(t.addr.clone(), Protocol::Paired))
        .collect();
    let proxy = spawn_proxy(connector.clone()).await;
    for host in &hosts {
        round_trip(proxy, host, b"still me").await;
    }
    assert_eq!(a.seen.ids.lock().unwrap().last(), Some(&ids_a[0]));
    assert_eq!(b.seen.ids.lock().unwrap().last(), Some(&ids_b[0]));

    // A different master secret is a stranger.
    let stranger = common::connector(rand::random());
    assert_ne!(stranger.client_id(a.id()), ids_a[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_endpoint_is_closed_and_reopened() {
    let t = TestServer::start().await;
    let connector = Arc::new(connector(rand::random()).idle_timeout(Duration::from_millis(300)));
    let host = connector.add_link(&t.invite_link().await).await.unwrap();
    let proxy = spawn_proxy(connector).await;
    let before = t.seen.count();

    round_trip(proxy, &host, b"one").await;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    round_trip(proxy, &host, b"two").await;
    assert_eq!(t.seen.count() - before, 2, "expected a fresh connection");
}

#[tokio::test(flavor = "multi_thread")]
async fn network_change_keeps_working() {
    let t = TestServer::start().await;
    let (connector, proxy, host) = paired(&t).await;
    round_trip(proxy, &host, b"before").await;
    assert_eq!(connector.network_change().await, 1);
    round_trip(proxy, &host, b"after").await;

    // Endpoints that are closed aren't told.
    connector.close().await;
    assert_eq!(connector.network_change().await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_pairing_leaves_nothing_registered() {
    let t = TestServer::start().await;
    let connector = connector(rand::random());
    let mut link = t.invite_link().await;
    link.invite = Some(kith_server::InviteToken::generate());
    let err = connector.add_link(&link).await.unwrap_err();
    assert!(err.to_string().contains("unknown invite"), "{err}");
    assert!(connector.hosts().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn probe_tells_reachable_not_paired_and_unreachable() {
    let t = TestServer::start().await;

    // Not registered yet: a temporary endpoint dials, as before adding.
    let master = rand::random();
    let connector = Arc::new(common::connector(master));
    assert_eq!(connector.probe(t.addr.clone()).await, Probe::NotPaired);
    assert!(connector.hosts().is_empty());

    // Paired: the probe's connection is kept for the streams that follow,
    // and a live one answers without dialling again.
    let host = connector.add_link(&t.invite_link().await).await.unwrap();
    let before = t.seen.count();
    assert_eq!(connector.probe(t.addr.clone()).await, Probe::Reachable);
    assert_eq!(connector.probe(t.id()).await, Probe::Reachable);
    let proxy = spawn_proxy(connector.clone()).await;
    round_trip(proxy, &host, b"after probing").await;
    assert_eq!(
        t.seen.count() - before,
        1,
        "probe and stream share one connection"
    );

    // The same phone, not registered (e.g. removed and about to be added
    // again without an invite): still allowed.
    let fresh = common::connector(master);
    assert_eq!(fresh.probe(t.addr.clone()).await, Probe::Reachable);

    // Removed from the server.
    assert!(
        t.server
            .remove_client(connector.client_id(t.id()))
            .await
            .unwrap()
    );
    let mut probe = Probe::Reachable;
    for _ in 0..50 {
        probe = connector.probe(t.id()).await;
        if probe != Probe::Reachable {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(probe, Probe::NotPaired);

    // Open mode.
    let dumbpipe = spawn_dumbpipe_listener(spawn_upstream().await).await;
    assert_eq!(connector.probe(dumbpipe.clone()).await, Probe::Reachable);
    connector.add(dumbpipe.clone(), Protocol::Dumbpipe);
    assert_eq!(connector.probe(dumbpipe.id).await, Probe::Reachable);

    // Nothing to dial: no addresses and no address lookup.
    let nowhere = SecretKey::generate().public();
    let probe = tokio::time::timeout(Duration::from_secs(5), connector.probe(nowhere))
        .await
        .expect("should fail fast");
    assert!(matches!(probe, Probe::Unreachable(_)), "{probe:?}");
}
