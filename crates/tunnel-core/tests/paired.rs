//! SOCKS → iroh (paired mode) → TCP, against an in-process `KithServer`
//! forwarding to a TCP upstream, as `kith serve` does.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use std::str::FromStr;

use async_trait::async_trait;
use iroh::endpoint::presets;
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use kith_server::{Hooks, InviteOptions, KithServer, MemoryStore, Store, proxy_to_tcp};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tunnel_core::kith_proto::{ALPN, AddLink, ExposedLabel, read_frame, write_frame};
use tunnel_core::{ConnectionState, IrohConnector, Probe, Protocol, TargetId, host_for};

use common::{
    connector, local_endpoint, next_status, round_trip, socks_connect, spawn_dumbpipe_listener,
    spawn_proxy, spawn_upstream,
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
        tokio::spawn(proxy_to_tcp(server.listener().unwrap(), upstream));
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
    /// and port, as a restarted `kith serve` would be.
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

#[test]
fn paired_round_trip_with_half_close() {
    common::run(async {
        let t = TestServer::start().await;
        let (_connector, proxy, host) = paired(&t).await;
        round_trip(proxy, &host, &body(1_000_000)).await;
    });
}

#[test]
fn many_socks_connections_share_one_kith_connection() {
    common::run(async {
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
                        tokio::spawn(
                            async move { round_trip(proxy, &host, &body(10_000 + i)).await },
                        )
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
    });
}

#[test]
fn unpaired_and_removed_phones_are_not_allowed() {
    common::run(async {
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
    });
}

#[test]
fn server_restart_reconnects_by_itself() {
    common::run(async {
        let t = TestServer::start().await;
        let connector = Arc::new(
            connector(rand::random())
                .redial_backoff(Duration::from_millis(100), Duration::from_millis(500)),
        );
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let proxy = spawn_proxy(connector.clone()).await;
        let mut events = connector.subscribe();
        round_trip(proxy, &host, b"before").await;
        let before = t.seen.count();
        assert_eq!(connector.status(t.id()).unwrap().generation, 1);

        // The server closes its connections as it shuts down, and the phone
        // dials again at once: the new server answers, or the old one
        // refuses while it closes and the background dialler finds the new
        // one.
        let t = t.restart().await;
        loop {
            let status = next_status(&mut events, t.id(), Duration::from_secs(10)).await;
            // Before the restart, the path may still change.
            if let ConnectionState::Connected { .. } = status.state
                && status.generation > 1
            {
                assert_eq!(status.generation, 2);
                break;
            }
        }
        round_trip(proxy, &host, b"after").await;
        round_trip(proxy, &host, b"again").await;
        assert_eq!(t.seen.count() - before, 1, "expected one new connection");
        assert_eq!(connector.status(t.id()).unwrap().generation, 2);
    });
}

#[test]
fn auto_picks_what_the_server_speaks() {
    common::run(async {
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
    });
}

#[test]
fn identity_is_per_server_and_stable() {
    common::run(async {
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
    });
}

#[test]
fn backends_have_their_own_identity_per_app() {
    common::run(async {
        let backend = TestServer::start().await;
        let (app, other_app) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let connector = Arc::new(common::connector(rand::random()));
        let host = connector
            .add_backend_link(app, &backend.invite_link().await)
            .await
            .unwrap();
        assert_eq!(host, TargetId::backend(app, backend.id()).host());
        assert_eq!(
            host,
            format!("{}.{}.alt", backend.id().to_z32(), app.to_z32())
        );
        let proxy = spawn_proxy(connector.clone()).await;
        round_trip(proxy, &host, b"as the app's backend").await;

        // The server knows the phone by its identity for (app, backend)
        // only: not for the backend as an app of its own, nor for another
        // app using the same backend.
        let me = connector.client_id(TargetId::backend(app, backend.id()));
        let clients = backend.store.list_clients().await.unwrap();
        assert_eq!(clients.iter().map(|c| c.id).collect::<Vec<_>>(), [me]);
        assert_eq!(backend.seen.ids.lock().unwrap().last(), Some(&me));
        assert_ne!(me, connector.client_id(backend.id()));
        assert_ne!(
            me,
            connector.client_id(TargetId::backend(other_app, backend.id()))
        );

        // Only the registered host is reachable.
        let own = connector.add(backend.addr.clone(), Protocol::Paired);
        assert_eq!(own, host_for(backend.id()));
        let (_, reply) = socks_connect(proxy, &own).await;
        assert_eq!(reply, 0x02, "the own server's identity isn't paired");
        let other = connector.add_backend(other_app, backend.addr.clone(), Protocol::Paired);
        let (_, reply) = socks_connect(proxy, &other).await;
        assert_eq!(reply, 0x02, "another app's identity isn't paired");
        let unregistered = TargetId::backend(SecretKey::generate().public(), backend.id()).host();
        let (_, reply) = socks_connect(proxy, &unregistered).await;
        assert_eq!(reply, 0x04);
        round_trip(proxy, &host, b"still fine").await;

        // Removing the app removes its backends, and nothing else.
        assert_eq!(connector.remove_app(app), 1);
        let mut hosts = connector.hosts();
        hosts.sort();
        let mut expected = vec![own, other];
        expected.sort();
        assert_eq!(hosts, expected);
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04);
    });
}

/// The server sees which app a backend stream is from.
#[test]
fn backend_streams_say_which_app_they_are_from() {
    common::run(async {
        let key = SecretKey::generate();
        let endpoint = bind(&key, "127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = endpoint.addr();
        let server = KithServer::new(MemoryStore::new());
        let mut listener = server.listener().unwrap();
        tokio::spawn(async move {
            while let Some((mut stream, client)) = listener.accept().await {
                let from = client.from.map(|id| id.to_z32()).unwrap_or_default();
                stream.write_all(from.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let _router = server.register(Router::builder(endpoint)).spawn();

        let app = SecretKey::generate().public();
        let connector = Arc::new(common::connector(rand::random()));
        let mut hosts = Vec::new();
        for target in [TargetId::own(addr.id), TargetId::backend(app, addr.id)] {
            let token = server
                .create_invite(InviteOptions::default())
                .await
                .unwrap();
            let link = AddLink::new(addr.clone(), Some(token));
            let host = if target.is_own() {
                connector.add_link(&link).await
            } else {
                connector.add_backend_link(app, &link).await
            };
            hosts.push(host.unwrap());
        }
        let proxy = spawn_proxy(connector).await;
        for (host, expected) in hosts.iter().zip([String::new(), app.to_z32()]) {
            let (mut s, reply) = socks_connect(proxy, host).await;
            assert_eq!(reply, 0x00);
            let mut from = String::new();
            s.read_to_string(&mut from).await.unwrap();
            assert_eq!(from, expected, "{host}");
        }
    });
}

/// Sends `body` through the proxy to `host`, half-closes and returns the
/// SOCKS reply and what came back (empty after a reset).
async fn exchange(proxy: SocketAddr, host: &str, body: &[u8]) -> (u8, Vec<u8>) {
    let (mut s, reply) = socks_connect(proxy, host).await;
    if reply != 0x00 {
        return (reply, Vec::new());
    }
    s.write_all(body).await.unwrap();
    s.shutdown().await.unwrap();
    let mut response = Vec::new();
    s.read_to_end(&mut response).await.ok();
    (reply, response)
}

/// Replies with `tag` plus what it read, once the client has finished.
async fn spawn_tagged_upstream(tag: &'static [u8]) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                s.read_to_end(&mut buf).await.unwrap();
                s.write_all(tag).await.unwrap();
                s.write_all(&buf).await.unwrap();
                s.shutdown().await.unwrap();
            });
        }
    });
    addr
}

#[test]
fn exposed_hosts_go_over_the_apps_connection() {
    common::run(async {
        let t = TestServer::start().await;
        t.server
            .expose("dev".parse().unwrap(), spawn_tagged_upstream(b"dev:").await);
        let (_connector, proxy, host) = paired(&t).await;
        let dev = ExposedLabel::from_str("dev").unwrap().host(t.id());
        let before = t.seen.count();

        assert_eq!(
            exchange(proxy, &dev, b"hi").await,
            (0x00, b"dev:hi".to_vec())
        );
        let loud = dev.to_uppercase() + ".";
        assert_eq!(
            exchange(proxy, &loud, b"hi").await,
            (0x00, b"dev:hi".to_vec())
        );
        round_trip(proxy, &host, b"app").await;
        assert_eq!(
            t.seen.count() - before,
            1,
            "one connection for the app and its exposed hosts"
        );

        // Nothing exposed by that name: the server resets the stream.
        let nope = ExposedLabel::from_str("nope").unwrap().host(t.id());
        assert_eq!(exchange(proxy, &nope, b"hi").await, (0x00, Vec::new()));
        // Exposed hosts of apps that aren't added go nowhere.
        let unknown = ExposedLabel::from_str("dev")
            .unwrap()
            .host(SecretKey::generate().public());
        assert_eq!(exchange(proxy, &unknown, b"hi").await.0, 0x04);
        round_trip(proxy, &host, b"still fine").await;
    });
}

#[test]
fn servers_that_cant_expose_refuse_exposed_hosts() {
    common::run(async {
        let connector = Arc::new(connector(rand::random()));
        let proxy = spawn_proxy(connector.clone()).await;
        let dev = |id| ExposedLabel::from_str("dev").unwrap().host(id);

        // Open mode, found out by the CONNECT for the exposed host, and once
        // learned.
        let dumbpipe = spawn_dumbpipe_listener(spawn_upstream().await).await;
        let id = dumbpipe.id;
        let host = connector.add(dumbpipe, Protocol::Auto);
        assert_eq!(exchange(proxy, &dev(id), b"hi").await.0, 0x05);
        round_trip(proxy, &host, b"app").await;
        assert_eq!(connector.protocol(id), Some(Protocol::Dumbpipe));
        assert_eq!(exchange(proxy, &dev(id), b"hi").await.0, 0x05);

        // A paired-mode server from before exposed hosts: its welcome says
        // nothing about them, and it would serve the app on any stream.
        let endpoint = local_endpoint(vec![]).await;
        let addr = endpoint.addr();
        let _router = Router::builder(endpoint).accept(ALPN, OldServer).spawn();
        let host = connector.add(addr.clone(), Protocol::Paired);
        assert_eq!(
            exchange(proxy, &host, b"hi").await,
            (0x00, b"old:hi".to_vec())
        );
        assert_eq!(exchange(proxy, &dev(addr.id), b"hi").await.0, 0x05);
        assert_eq!(
            exchange(proxy, &host, b"hi").await,
            (0x00, b"old:hi".to_vec())
        );
    });
}

/// `kith/0` as servers spoke it before exposed hosts: a welcome without
/// `exposes`, and every stream to the app (here: "old:" plus what it read),
/// whatever its header says. Lets every phone in.
#[derive(Debug, Clone)]
struct OldServer;

impl ProtocolHandler for OldServer {
    async fn accept(&self, conn: iroh::endpoint::Connection) -> Result<(), AcceptError> {
        let mut welcome = conn.open_uni().await?;
        write_frame(&mut welcome, &serde_json::json!({"version": 0}))
            .await
            .unwrap();
        welcome.finish().unwrap();
        while let Ok((mut send, mut recv)) = conn.accept_bi().await {
            tokio::spawn(async move {
                let _: serde_json::Value = read_frame(&mut recv).await.unwrap();
                let data = recv.read_to_end(1024).await.unwrap();
                send.write_all(b"old:").await.unwrap();
                send.write_all(&data).await.unwrap();
                send.finish().unwrap();
                send.stopped().await.ok();
            });
        }
        Ok(())
    }
}

#[test]
fn idle_endpoint_is_closed_and_reopened() {
    common::run(async {
        let t = TestServer::start().await;
        let connector =
            Arc::new(connector(rand::random()).idle_timeout(Duration::from_millis(300)));
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let proxy = spawn_proxy(connector).await;
        let before = t.seen.count();

        round_trip(proxy, &host, b"one").await;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        round_trip(proxy, &host, b"two").await;
        assert_eq!(t.seen.count() - before, 2, "expected a fresh connection");
    });
}

/// A connection only goes idle once no stream has been open for the idle
/// timeout: a stream held open longer keeps it, on the same generation, and
/// still works. Apps rely on this (web/kith.d.ts: going idle loses no
/// stream).
#[test]
fn open_stream_keeps_the_connection_from_going_idle() {
    common::run(async {
        let t = TestServer::start().await;
        let connector =
            Arc::new(connector(rand::random()).idle_timeout(Duration::from_millis(300)));
        let host = connector.add_link(&t.invite_link().await).await.unwrap();
        let id = tunnel_core::id_from_host(&host).unwrap();
        let proxy = spawn_proxy(connector.clone()).await;

        let (mut stream, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x00);
        let generation = connector.status(id).unwrap().generation;
        tokio::time::sleep(Duration::from_millis(1000)).await;
        let status = connector.status(id).unwrap();
        assert!(
            matches!(status.state, ConnectionState::Connected { .. }),
            "{status:?}"
        );
        assert_eq!(status.generation, generation);
        stream.write_all(b"held").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert_eq!(response, b"got:held");
        drop(stream);

        // Then unused for the idle timeout: idle.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let status = connector.status(id).unwrap();
        assert!(matches!(status.state, ConnectionState::Idle), "{status:?}");
    });
}

#[test]
fn network_change_keeps_working() {
    common::run(async {
        let t = TestServer::start().await;
        let (connector, proxy, host) = paired(&t).await;
        round_trip(proxy, &host, b"before").await;
        assert_eq!(connector.network_change().await, 1);
        round_trip(proxy, &host, b"after").await;

        // Endpoints that are closed aren't told.
        connector.close().await;
        assert_eq!(connector.network_change().await, 0);
    });
}

#[test]
fn failed_pairing_leaves_nothing_registered() {
    common::run(async {
        let t = TestServer::start().await;
        let connector = connector(rand::random());
        let mut link = t.invite_link().await;
        link.invite = Some(kith_server::InviteToken::generate());
        let err = connector.add_link(&link).await.unwrap_err();
        assert!(err.to_string().contains("unknown invite"), "{err}");
        assert!(connector.hosts().is_empty());
    });
}

#[test]
fn pairing_that_times_out_or_is_cancelled_leaves_nothing_registered() {
    common::run(async {
        // A socket that never answers, so iroh would keep trying for a minute.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr(silent.local_addr().unwrap());
        let link = AddLink::new(addr, Some(kith_server::InviteToken::generate()));

        // Bounded by the dial timeout...
        let connector = connector(rand::random()).dial_timeout(Duration::from_millis(300));
        let err = connector.add_link(&link).await.unwrap_err();
        assert!(err.to_string().contains("no answer"), "{err}");
        assert!(connector.hosts().is_empty());

        // ...or dropped before (as the app's own timeout does).
        let connector = common::connector(rand::random());
        let added = tokio::time::timeout(Duration::from_millis(300), connector.add_link(&link));
        assert!(added.await.is_err(), "should still be dialling");
        assert!(connector.hosts().is_empty());
        assert_eq!(connector.protocol(link.addr().id), None);
    });
}

#[test]
fn failed_pairing_keeps_a_registered_server_as_it_was() {
    common::run(async {
        // An open-mode server, added without an invite and used.
        let dumbpipe = spawn_dumbpipe_listener(spawn_upstream().await).await;
        let id = dumbpipe.id;
        let connector = Arc::new(connector(rand::random()));
        let host = connector
            .add_link(&AddLink::new(dumbpipe.clone(), None))
            .await
            .unwrap();
        let proxy = spawn_proxy(connector.clone()).await;
        round_trip(proxy, &host, b"open").await;
        assert_eq!(connector.protocol(id), Some(Protocol::Dumbpipe));

        // A link with an invite for it: it doesn't speak the pairing
        // protocol, so pairing fails, and the server stays as it was.
        let link = AddLink::new(dumbpipe, Some(kith_server::InviteToken::generate()));
        connector.add_link(&link).await.unwrap_err();
        assert_eq!(connector.hosts(), vec![host.clone()]);
        assert_eq!(connector.protocol(id), Some(Protocol::Dumbpipe));
        round_trip(proxy, &host, b"still open").await;
    });
}

#[test]
fn probe_tells_reachable_not_paired_and_unreachable() {
    common::run(async {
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
    });
}
