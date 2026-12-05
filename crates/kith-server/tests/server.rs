//! Paired mode end to end: a server endpoint with a router and phone
//! endpoints using kith-proto's client helpers. Loopback only: relays and
//! address lookup are disabled, so phones dial the direct addresses in the
//! server's `EndpointAddr`.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use iroh::endpoint::{Connection, ConnectionError, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey};
use kith_proto::close_code::{NOT_PAIRED, PROTOCOL_ERROR, UNAVAILABLE};
use kith_proto::{
    ALPN, ConnectError, InviteToken, PAIR_ALPN, PairClientError, PairError, StreamHeader, connect,
    open_stream, pair,
};
use kith_server::{
    ClientRecord, ExposeTarget, Hooks, InviteOptions, KithListener, KithProtocol, KithServer,
    LinkStyle, MemoryStore, invite_link, proxy_to_tcp,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use common::DIAL_TIMEOUT;

async fn local_endpoint() -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// Counts connections on [`ALPN`] before handing them to the real handler.
#[derive(Debug, Clone)]
struct Counting {
    inner: KithProtocol,
    count: Arc<AtomicUsize>,
}

impl ProtocolHandler for Counting {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.inner.accept(connection).await
    }
}

struct TestServer {
    server: KithServer,
    addr: EndpointAddr,
    alpn_connections: Arc<AtomicUsize>,
    router: Router,
}

async fn start(server: KithServer) -> TestServer {
    let endpoint = local_endpoint().await;
    let addr = endpoint.addr();
    let count = Arc::new(AtomicUsize::new(0));
    let router = Router::builder(endpoint)
        .accept(
            ALPN,
            Counting {
                inner: server.protocol(),
                count: count.clone(),
            },
        )
        .accept(PAIR_ALPN, server.pair_protocol())
        .spawn();
    TestServer {
        server,
        addr,
        alpn_connections: count,
        router,
    }
}

/// A server with an echo app: every stream gets back what it sent.
async fn start_echo() -> TestServer {
    let server = KithServer::new(MemoryStore::new());
    spawn_echo(server.listener().unwrap());
    assert!(server.listener().is_none(), "one listener per server");
    start(server).await
}

fn spawn_echo(mut listener: KithListener) {
    tokio::spawn(async move {
        while let Some((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(stream);
                tokio::io::copy(&mut r, &mut w).await.unwrap();
                w.shutdown().await.unwrap();
            });
        }
    });
}

impl TestServer {
    async fn invite(&self, options: InviteOptions) -> InviteToken {
        self.server.create_invite(options).await.unwrap()
    }

    /// A new phone endpoint, paired.
    async fn paired_phone(&self) -> Endpoint {
        let phone = local_endpoint().await;
        let token = self.invite(InviteOptions::default()).await;
        pair(&phone, self.addr.clone(), &token, DIAL_TIMEOUT)
            .await
            .unwrap();
        phone
    }

    async fn pair(&self, phone: &Endpoint, token: &InviteToken) -> Result<(), PairClientError> {
        pair(phone, self.addr.clone(), token, DIAL_TIMEOUT).await
    }
}

/// Sends `data` on a new stream and returns what came back.
async fn echo(conn: &Connection, data: &[u8]) -> Vec<u8> {
    let (mut send, mut recv) = open_stream(conn, &StreamHeader::default()).await.unwrap();
    let write = async {
        send.write_all(data).await.unwrap();
        send.finish().unwrap();
    };
    let read = async { recv.read_to_end(usize::MAX).await.unwrap() };
    tokio::join!(write, read).1
}

fn rejected(result: Result<(), PairClientError>) -> PairError {
    match result {
        Err(PairClientError::Rejected(reason)) => reason,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn closed_with(reason: ConnectionError) -> Option<u64> {
    match reason {
        ConnectionError::ApplicationClosed(close) => Some(close.error_code.into_inner()),
        _ => None,
    }
}

#[test]
fn pair_then_many_streams_over_one_connection() {
    common::run(async {
        let t = start_echo().await;
        let phone = local_endpoint().await;
        let token = t
            .invite(InviteOptions {
                label: Some("test phone".into()),
                ..Default::default()
            })
            .await;
        // The link is what the phone would scan. Full, since there is no relay
        // here (see tests/invite.rs for short links).
        let link: kith_proto::AddLink =
            invite_link(t.router.endpoint().addr(), token, LinkStyle::Full)
                .to_string()
                .parse()
                .unwrap();
        pair(
            &phone,
            link.addr().clone(),
            &link.invite.unwrap(),
            DIAL_TIMEOUT,
        )
        .await
        .unwrap();

        let clients = t.server.store().list_clients().await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].id, phone.id());
        assert_eq!(clients[0].label.as_deref(), Some("test phone"));

        let conn = Arc::new(connect(&phone, t.addr.clone()).await.unwrap());
        let tasks: Vec<_> = (0..20u32)
            .map(|i| {
                let conn = conn.clone();
                tokio::spawn(async move {
                    let data: Vec<u8> = (0..50_000 + i * 1000).map(|b| (b ^ i) as u8).collect();
                    let back = echo(&conn, &data).await;
                    assert!(back == data, "stream {i} corrupted");
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(t.alpn_connections.load(Ordering::SeqCst), 1);

        let clients = t.server.store().list_clients().await.unwrap();
        assert!(clients[0].last_seen.is_some());
    });
}

#[test]
fn unknown_client_is_not_paired() {
    common::run(async {
        let t = start_echo().await;
        let phone = local_endpoint().await;
        let err = connect(&phone, t.addr.clone()).await.unwrap_err();
        assert!(matches!(err, ConnectError::NotPaired), "{err:?}");
    });
}

#[test]
fn single_use_invite_race() {
    common::run(async {
        let t = start_echo().await;
        let token = t.invite(InviteOptions::default()).await;
        let (a, b) = tokio::join!(local_endpoint(), local_endpoint());
        let (ra, rb) = tokio::join!(t.pair(&a, &token), t.pair(&b, &token));
        let (winner, loser) = match (ra, rb) {
            (Ok(()), other) => (a, rejected(other)),
            (other, Ok(())) => (b, rejected(other)),
            (ra, rb) => panic!("nobody won: {ra:?} {rb:?}"),
        };
        assert_eq!(loser, PairError::UsedUp);
        let clients = t.server.store().list_clients().await.unwrap();
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].id, winner.id());
    });
}

#[test]
fn invite_rules() {
    common::run(async {
        let t = start_echo().await;
        let phones = [
            local_endpoint().await,
            local_endpoint().await,
            local_endpoint().await,
        ];

        let expired = t
            .invite(InviteOptions {
                expires_in: Some(Duration::ZERO),
                ..Default::default()
            })
            .await;
        assert_eq!(
            rejected(t.pair(&phones[0], &expired).await),
            PairError::Expired
        );

        let unknown = InviteToken::generate();
        assert_eq!(
            rejected(t.pair(&phones[0], &unknown).await),
            PairError::Unknown
        );

        let twice = t
            .invite(InviteOptions {
                uses: 2,
                ..Default::default()
            })
            .await;
        t.pair(&phones[0], &twice).await.unwrap();
        // Pairing again doesn't use up the invite.
        t.pair(&phones[0], &twice).await.unwrap();
        t.pair(&phones[1], &twice).await.unwrap();
        assert_eq!(
            rejected(t.pair(&phones[2], &twice).await),
            PairError::UsedUp
        );

        // Revoked: gone entirely.
        let revoked = t.invite(InviteOptions::default()).await;
        assert!(
            t.server
                .store()
                .revoke_invite(revoked.hash())
                .await
                .unwrap()
        );
        assert_eq!(
            rejected(t.pair(&phones[2], &revoked).await),
            PairError::Unknown
        );

        for phone in &phones[..2] {
            connect(phone, t.addr.clone()).await.unwrap();
        }
        assert!(matches!(
            connect(&phones[2], t.addr.clone()).await,
            Err(ConnectError::NotPaired)
        ));
    });
}

#[test]
fn removed_client_is_disconnected_and_not_paired() {
    common::run(async {
        let t = start_echo().await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();
        assert_eq!(echo(&conn, b"hi").await, b"hi");

        assert!(t.server.remove_client(phone.id()).await.unwrap());
        // The live connection is closed too, not just future ones.
        let reason = tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .unwrap();
        assert_eq!(closed_with(reason), Some(NOT_PAIRED.into_inner()));
        assert!(matches!(
            connect(&phone, t.addr.clone()).await,
            Err(ConnectError::NotPaired)
        ));
        assert!(!t.server.remove_client(phone.id()).await.unwrap());
    });
}

#[test]
fn removal_through_the_store_needs_revalidate() {
    common::run(async {
        let t = start_echo().await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        // As if another process edited the store.
        assert!(t.server.store().remove_client(phone.id()).await.unwrap());
        assert_eq!(echo(&conn, b"still").await, b"still");
        t.server.revalidate().await.unwrap();
        let reason = tokio::time::timeout(Duration::from_secs(5), conn.closed())
            .await
            .unwrap();
        assert_eq!(closed_with(reason), Some(NOT_PAIRED.into_inner()));
    });
}

#[derive(Default)]
struct TestHooks {
    admit: Mutex<Option<EndpointId>>,
    deny: Mutex<Option<EndpointId>>,
    paired: Mutex<Vec<ClientRecord>>,
}

#[async_trait]
impl Hooks for TestHooks {
    async fn authorize(&self, client: EndpointId) -> Option<bool> {
        if *self.admit.lock().unwrap() == Some(client) {
            Some(true)
        } else if *self.deny.lock().unwrap() == Some(client) {
            Some(false)
        } else {
            None
        }
    }

    async fn paired(&self, client: &ClientRecord) {
        self.paired.lock().unwrap().push(client.clone());
    }
}

#[test]
fn hooks_decide_and_hear_about_pairing() {
    common::run(async {
        let hooks = Arc::new(TestHooks::default());
        let server = KithServer::with_hooks(MemoryStore::new(), hooks.clone());
        spawn_echo(server.listener().unwrap());
        let t = start(server).await;

        // Admitted by the hook without ever pairing.
        let admitted = local_endpoint().await;
        *hooks.admit.lock().unwrap() = Some(admitted.id());
        let conn = connect(&admitted, t.addr.clone()).await.unwrap();
        assert_eq!(echo(&conn, b"hook").await, b"hook");
        assert!(t.server.store().list_clients().await.unwrap().is_empty());

        // Told about a pairing, with the stored record.
        let phone = t.paired_phone().await;
        let paired = hooks.paired.lock().unwrap().clone();
        assert_eq!(paired.len(), 1);
        assert_eq!(paired[0].id, phone.id());

        // Denied by the hook: pairing refused and the invite left unused.
        let denied = local_endpoint().await;
        *hooks.deny.lock().unwrap() = Some(denied.id());
        let token = t.invite(InviteOptions::default()).await;
        assert_eq!(rejected(t.pair(&denied, &token).await), PairError::Denied);
        let invites = t.server.store().list_invites().await.unwrap();
        let invite = invites
            .iter()
            .find(|i| i.token_hash == token.hash())
            .unwrap();
        assert_eq!(invite.uses_left, 1);
        assert_eq!(hooks.paired.lock().unwrap().len(), 1);
    });
}

#[test]
fn bad_header_resets_only_that_stream() {
    common::run(async {
        let t = start_echo().await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        for garbage in [
            &b"\x00\x01{"[..],
            b"\x00\x02[]",
            b"\x00\x0f{\"from\":\"Bad!\"}",
            b"\xff\xff",
        ] {
            let (mut send, mut recv) = conn.open_bi().await.unwrap();
            send.write_all(garbage).await.unwrap();
            let err = tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(1024))
                .await
                .expect("stream should be reset")
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("error {}", PROTOCOL_ERROR.into_inner())),
                "{err}"
            );
        }
        // The connection is fine.
        assert_eq!(echo(&conn, b"ok").await, b"ok");
    });
}

#[test]
fn streams_are_refused_without_a_listener() {
    common::run(async {
        let t = start(KithServer::new(MemoryStore::new())).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();
        let (_send, mut recv) = open_stream(&conn, &StreamHeader::default()).await.unwrap();
        let err = recv.read_to_end(1024).await.unwrap_err();
        assert!(
            err.to_string()
                .contains(&format!("error {}", UNAVAILABLE.into_inner())),
            "{err}"
        );
    });
}

#[cfg(feature = "axum")]
#[test]
fn axum_handlers_see_the_client() {
    common::run(async {
        use axum::extract::ConnectInfo;
        use axum::routing::get;
        use kith_server::ClientInfo;

        let server = KithServer::new(MemoryStore::new());
        let app = axum::Router::new().route(
            "/",
            get(|ConnectInfo(client): ConnectInfo<ClientInfo>| async move {
                format!(
                    "id={} from={:?} exposed={:?}",
                    client.id, client.from, client.exposed
                )
            }),
        );
        server.expose("dev".parse().unwrap(), ExposeTarget::Listener);
        let listener = server.listener().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<ClientInfo>(),
            )
            .await
            .unwrap();
        });
        let t = start(server).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        for (from, label) in [
            (None, None),
            (Some(SecretKey::generate().public()), None),
            (None, Some("dev")),
        ] {
            let header = StreamHeader {
                from,
                exposed: label.map(|l| l.parse().unwrap()),
            };
            let (mut send, mut recv) = open_stream(&conn, &header).await.unwrap();
            send.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let response = String::from_utf8(recv.read_to_end(64 * 1024).await.unwrap()).unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
            let body = response.split("\r\n\r\n").nth(1).unwrap();
            assert_eq!(
                body,
                format!(
                    "id={} from={from:?} exposed={:?}",
                    phone.id(),
                    header.exposed
                )
            );
        }
    });
}

/// The status line of `GET /` with `extra` headers, on a new stream; an
/// empty string if the server reset the stream instead.
#[cfg(feature = "axum")]
async fn status_of(conn: &Connection, header: &StreamHeader, extra: &str) -> String {
    let (mut send, mut recv) = open_stream(conn, header).await.unwrap();
    let host = if extra.contains("Host:") {
        ""
    } else {
        "Host: x\r\n"
    };
    let request = format!("GET / HTTP/1.1\r\n{host}Connection: close\r\n{extra}\r\n");
    send.write_all(request.as_bytes()).await.unwrap();
    let Ok(response) = recv.read_to_end(64 * 1024).await else {
        return String::new();
    };
    let response = String::from_utf8(response).unwrap();
    response.lines().next().unwrap().to_owned()
}

#[cfg(feature = "axum")]
#[test]
fn cross_site_guard_refuses_other_sites_requests() {
    common::run(async {
        use axum::routing::get;
        use kith_server::{ClientInfo, cross_site_guard};

        let server = KithServer::new(MemoryStore::new());
        let hits = Arc::new(AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new()
            .route(
                "/",
                get(move || async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }),
            )
            .layer(axum::middleware::from_fn(cross_site_guard));
        let listener = server.listener().unwrap();
        tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<ClientInfo>(),
            )
            .await
            .unwrap();
        });
        let t = start(server).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        let own = StreamHeader::default();
        let ok = "HTTP/1.1 200 OK";
        let forbidden = "HTTP/1.1 403 Forbidden";
        assert_eq!(status_of(&conn, &own, "").await, ok);
        assert_eq!(
            status_of(&conn, &own, "Sec-Fetch-Site: same-origin\r\n").await,
            ok
        );
        assert_eq!(status_of(&conn, &own, "Sec-Fetch-Site: none\r\n").await, ok);
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        // A page in a frame, e.g. what the server exposes, opening a
        // WebSocket: a GET, with an Origin that isn't the app's. axum drops
        // a connection that asked for an upgrade and didn't get one without
        // a clean end, so the 403 may arrive as a reset.
        let ws = "Sec-Fetch-Site: cross-site\r\nOrigin: https://dev-x.alt\r\n\
                  Upgrade: websocket\r\nConnection: Upgrade\r\n";
        let status = status_of(&conn, &own, ws).await;
        assert!(status.is_empty() || status == forbidden, "{status}");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "the handler never saw it");
        assert_eq!(
            status_of(&conn, &own, "Sec-Fetch-Site: same-site\r\n").await,
            forbidden
        );

        let app_id = SecretKey::generate().public();
        let backend = StreamHeader {
            from: Some(app_id),
            ..Default::default()
        };
        let from_app = format!(
            "Origin: https://{}.alt\r\nSec-Fetch-Site: cross-site\r\n",
            app_id.to_z32()
        );
        assert_eq!(status_of(&conn, &backend, &from_app).await, ok);
        assert_eq!(
            status_of(&conn, &backend, "Origin: https://dev-x.alt\r\n").await,
            forbidden
        );
        assert_eq!(hits.load(Ordering::SeqCst), 4);

        // What the server exposes and serves itself: its own pages and the
        // app's, by the host the request went to.
        let dev: kith_server::ExposedLabel = "dev".parse().unwrap();
        t.server.expose(dev.clone(), ExposeTarget::Listener);
        let exposed = StreamHeader {
            exposed: Some(dev.clone()),
            ..Default::default()
        };
        let host = dev.host(t.addr.id);
        let with = |origin: &str| format!("Host: {host}\r\nOrigin: {origin}\r\n");
        let app_origin = format!("https://{}.alt", t.addr.id.to_z32());
        assert_eq!(
            status_of(&conn, &exposed, &with(&format!("https://{host}"))).await,
            ok
        );
        assert_eq!(status_of(&conn, &exposed, &with(&app_origin)).await, ok);
        // The app's frame loading it.
        let frame = format!("Host: {host}\r\nSec-Fetch-Site: cross-site\r\n");
        assert_eq!(status_of(&conn, &exposed, &frame).await, ok);
        assert_eq!(hits.load(Ordering::SeqCst), 7);
        let sibling = format!(
            "https://{}",
            "web"
                .parse::<kith_server::ExposedLabel>()
                .unwrap()
                .host(t.addr.id)
        );
        assert_eq!(status_of(&conn, &exposed, &with(&sibling)).await, forbidden);
        assert_eq!(
            status_of(&conn, &exposed, &with("https://example.com")).await,
            forbidden
        );
        assert_eq!(hits.load(Ordering::SeqCst), 7);
    });
}

#[cfg(feature = "axum")]
#[test]
fn cross_site_guard_without_connect_info_fails_loudly() {
    common::run(async {
        use axum::routing::get;
        use kith_server::cross_site_guard;

        let server = KithServer::new(MemoryStore::new());
        let app = axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(cross_site_guard));
        let listener = server.listener().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let t = start(server).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();
        assert_eq!(
            status_of(
                &conn,
                &StreamHeader::default(),
                "Sec-Fetch-Site: same-origin\r\n"
            )
            .await,
            "HTTP/1.1 500 Internal Server Error"
        );
    });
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

/// Sends `data` on a stream for `label`, half-closes, and returns what came
/// back, or the stream's error.
async fn exposed_round_trip(
    conn: &Connection,
    header: StreamHeader,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let (mut send, mut recv) = open_stream(conn, &header).await.unwrap();
    // The server may have reset the stream already.
    send.write_all(data).await.ok();
    send.finish().ok();
    tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(64 * 1024))
        .await
        .expect("an answer or a reset")
        .map_err(|e| e.to_string())
}

fn exposed(label: &str) -> StreamHeader {
    StreamHeader {
        exposed: Some(label.parse().unwrap()),
        ..Default::default()
    }
}

fn is_reset_with(result: Result<Vec<u8>, String>, code: iroh::endpoint::VarInt) -> bool {
    matches!(result, Err(e) if e.contains(&format!("error {}", code.into_inner())))
}

#[test]
fn exposed_streams_go_to_their_target() {
    common::run(async {
        let t = start_echo().await;
        assert!(t.server.exposed().is_empty());
        let target = spawn_upstream().await;
        let dev: kith_server::ExposedLabel = "dev".parse().unwrap();
        assert_eq!(t.server.expose(dev.clone(), target), None);
        assert_eq!(
            t.server.exposed(),
            vec![(dev.clone(), ExposeTarget::Tcp(target))]
        );

        let phone = t.paired_phone().await;
        let conn = iroh::Endpoint::connect(&phone, t.addr.clone(), ALPN)
            .await
            .unwrap();
        let (conn, welcome) = kith_proto::wait_for_welcome(conn).await.unwrap();
        assert!(welcome.exposes, "the server says it handles exposed hosts");

        // To the target, not to the app (which echoes).
        assert_eq!(
            exposed_round_trip(&conn, exposed("dev"), b"hi")
                .await
                .unwrap(),
            b"got:hi"
        );
        assert_eq!(echo(&conn, b"app").await, b"app");

        // Nothing exposed by that name.
        let other = exposed_round_trip(&conn, exposed("nope"), b"hi").await;
        assert!(is_reset_with(other, UNAVAILABLE));

        // Only an app's own server exposes anything.
        let both = StreamHeader {
            from: Some(SecretKey::generate().public()),
            ..exposed("dev")
        };
        let both = exposed_round_trip(&conn, both, b"hi").await;
        assert!(is_reset_with(both, PROTOCOL_ERROR));

        // An invalid label in the header is a protocol error, as any bad header.
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let bad = br#"{"exposed":"DEV"}"#;
        send.write_all(&(bad.len() as u16).to_be_bytes())
            .await
            .unwrap();
        send.write_all(bad).await.unwrap();
        let err = recv.read_to_end(1024).await.unwrap_err().to_string();
        assert!(
            err.contains(&format!("error {}", PROTOCOL_ERROR.into_inner())),
            "{err}"
        );

        assert_eq!(t.server.unexpose(&dev), Some(ExposeTarget::Tcp(target)));
        assert_eq!(t.server.unexpose(&dev), None);
        let gone = exposed_round_trip(&conn, exposed("dev"), b"hi").await;
        assert!(is_reset_with(gone, UNAVAILABLE));

        // The connection is fine throughout.
        assert_eq!(echo(&conn, b"ok").await, b"ok");
    });
}

#[test]
fn exposed_streams_work_without_a_listener() {
    common::run(async {
        // An app that only exposes things, with no pages of its own.
        let t = start(KithServer::new(MemoryStore::new())).await;
        t.server
            .expose("5173".parse().unwrap(), spawn_upstream().await);
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();
        assert_eq!(
            exposed_round_trip(&conn, exposed("5173"), b"hi")
                .await
                .unwrap(),
            b"got:hi"
        );
    });
}

#[test]
fn exposed_streams_can_come_to_the_listener() {
    common::run(async {
        let server = KithServer::new(MemoryStore::new());
        let mut listener = server.listener().unwrap();
        let t = start(server).await;
        let dev: kith_server::ExposedLabel = "dev".parse().unwrap();
        assert_eq!(t.server.expose(dev.clone(), ExposeTarget::Listener), None);
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        let (mut send, _recv) = open_stream(&conn, &exposed("dev")).await.unwrap();
        send.write_all(b"hi").await.unwrap();
        let (_, client) = listener.accept().await.unwrap();
        assert_eq!(client.id, phone.id());
        assert_eq!(client.exposed, Some(dev.clone()));
        assert_eq!(client.from, None);

        // Labels not exposed never reach the listener.
        let other = exposed_round_trip(&conn, exposed("nope"), b"hi").await;
        assert!(is_reset_with(other, UNAVAILABLE));
        let (mut send, _recv) = open_stream(&conn, &StreamHeader::default()).await.unwrap();
        send.write_all(b"app").await.unwrap();
        let (_, client) = listener.accept().await.unwrap();
        assert_eq!(client.exposed, None, "the app's own stream comes next");

        // Exposed elsewhere now.
        let target = spawn_upstream().await;
        assert_eq!(t.server.expose(dev, target), Some(ExposeTarget::Listener));
        assert_eq!(
            exposed_round_trip(&conn, exposed("dev"), b"hi")
                .await
                .unwrap(),
            b"got:hi"
        );
    });
}

#[test]
fn proxy_to_tcp_refuses_exposed_streams() {
    common::run(async {
        let server = KithServer::new(MemoryStore::new());
        tokio::spawn(proxy_to_tcp(
            server.listener().unwrap(),
            spawn_upstream().await,
        ));
        server.expose("dev".parse().unwrap(), ExposeTarget::Listener);
        let t = start(server).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();
        let refused = exposed_round_trip(&conn, exposed("dev"), b"hi").await;
        assert!(is_reset_with(refused, UNAVAILABLE));
        let (mut send, mut recv) = open_stream(&conn, &StreamHeader::default()).await.unwrap();
        send.write_all(b"app").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(1024).await.unwrap(), b"got:app");
    });
}

#[test]
fn proxy_to_tcp_round_trip_with_half_close() {
    common::run(async {
        let server = KithServer::new(MemoryStore::new());
        tokio::spawn(proxy_to_tcp(
            server.listener().unwrap(),
            spawn_upstream().await,
        ));
        let t = start(server).await;
        let phone = t.paired_phone().await;
        let conn = connect(&phone, t.addr.clone()).await.unwrap();

        let body: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
        let (mut send, mut recv) = open_stream(&conn, &StreamHeader::default()).await.unwrap();
        send.write_all(&body).await.unwrap();
        // The upstream only answers after EOF, so this checks the half-close.
        send.finish().unwrap();
        let response = recv.read_to_end(2_000_000).await.unwrap();
        assert_eq!(&response[..4], b"got:");
        assert!(response[4..] == body[..], "body corrupted in transit");
    });
}
