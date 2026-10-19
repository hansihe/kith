//! `KithServer::invite` and short links end to end, without internet: a
//! local relay (iroh's test relay), a server and a phone on loopback.
//! The short link carries only the server's id and relay URL, so the phone
//! has to come in through the relay; the connection then moves to a direct
//! path.

mod common;

use std::time::Duration;

use iroh::endpoint::{Connection, presets};
use iroh::protocol::Router;
use iroh::test_utils::run_relay_server;
use iroh::tls::CaTlsConfig;
use iroh::{Endpoint, RelayMap, RelayMode};
use kith_proto::{StreamHeader, connect, open_stream, pair};
use kith_server::{InviteOptions, KithServer, LinkStyle, MemoryStore};

use common::DIAL_TIMEOUT;
use tokio::io::AsyncWriteExt;

async fn endpoint(relays: &RelayMap) -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Custom(relays.clone()))
        .ca_tls_config(CaTlsConfig::insecure_skip_verify())
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

/// Waits until `conn` has selected a path that isn't the relay.
async fn wait_for_direct(conn: &Connection) {
    loop {
        if conn
            .paths()
            .iter()
            .any(|p| p.is_selected() && !p.is_relay())
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[test]
fn short_link_pairs_through_the_relay_and_goes_direct() {
    common::run(async {
        let (relays, relay_url, _relay) = run_relay_server().await.unwrap();
        let server_endpoint = endpoint(&relays).await;
        let server = KithServer::new(MemoryStore::new());
        let mut listener = server.listener().unwrap();
        tokio::spawn(async move {
            while let Some((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = tokio::io::split(stream);
                    tokio::io::copy(&mut r, &mut w).await.unwrap();
                    w.shutdown().await.unwrap();
                });
            }
        });
        let router = server
            .register(Router::builder(server_endpoint.clone()))
            .spawn();

        let invite = server
            .invite(&server_endpoint, InviteOptions::default())
            .await
            .unwrap();
        let link = invite.link();
        assert_eq!(link.addr().id, server_endpoint.id());
        assert_eq!(link.addr().relay_urls().collect::<Vec<_>>(), [&relay_url]);
        assert_eq!(link.addr().ip_addrs().count(), 0, "{link}");
        assert_eq!(invite.to_string(), link.to_string());

        // The phone knows nothing but the link (its endpoint has no address
        // lookup), so this goes through the relay.
        let link: kith_proto::AddLink = invite.to_string().parse().unwrap();
        let phone = endpoint(&relays).await;
        pair(&phone, link.addr().clone(), &invite.token(), DIAL_TIMEOUT)
            .await
            .unwrap();
        let conn = connect(&phone, link.addr().clone()).await.unwrap();
        let (mut send, mut recv) = open_stream(&conn, &StreamHeader::default()).await.unwrap();
        send.write_all(b"hello").await.unwrap();
        send.finish().unwrap();
        assert_eq!(recv.read_to_end(100).await.unwrap(), b"hello");
        tokio::time::timeout(Duration::from_secs(10), wait_for_direct(&conn))
            .await
            .expect("the connection never left the relay");

        // A full link has the direct addresses too.
        let full = server
            .invite(
                &server_endpoint,
                InviteOptions {
                    link: LinkStyle::Full,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(full.link().addr().ip_addrs().next().is_some());
        assert!(full.link().addr().relay_urls().next().is_some());

        conn.close(0u32.into(), b"done");
        phone.close().await;
        router.shutdown().await.unwrap();
    });
}
