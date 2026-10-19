//! SOCKS → iroh → TCP, against an in-process listener that speaks dumbpipe's
//! protocol. Loopback only: relays and address lookup are disabled, so the
//! client dials the direct addresses in the server's `EndpointAddr`.
//!
//! Compatibility with the real `dumbpipe listen-tcp` is covered by
//! `e2e/check.py --iroh`.

mod common;

use std::sync::Arc;
use std::time::Duration;

use iroh::{EndpointAddr, SecretKey};
use tunnel_core::{IrohConnector, Probe, Protocol, host_for, id_from_host};

use common::{
    connector, round_trip, socks_connect, spawn_dumbpipe_listener, spawn_proxy, spawn_upstream,
};

#[test]
fn hostname_round_trips() {
    let id = SecretKey::generate().public();
    let host = host_for(id);
    assert_eq!(host.len(), 52 + ".alt".len());
    assert_eq!(id_from_host(&host), Some(id));
    assert_eq!(id_from_host(&format!("{}.", host.to_uppercase())), Some(id));
    assert_eq!(id_from_host("myapp.alt"), None);
    assert_eq!(id_from_host(&host.replace(".alt", ".com")), None);
}

#[test]
fn dumbpipe_round_trip_with_half_close() {
    common::run(async {
        let server = spawn_dumbpipe_listener(spawn_upstream().await).await;
        let connector = Arc::new(connector(rand::random()));
        let host = connector.add(server, Protocol::Dumbpipe);
        let proxy = spawn_proxy(connector).await;

        let body: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
        round_trip(proxy, &host, &body).await;
    });
}

#[test]
fn concurrent_connections_each_get_a_stream() {
    common::run(async {
        let server = spawn_dumbpipe_listener(spawn_upstream().await).await;
        let connector = Arc::new(connector(rand::random()));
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
    });
}

#[test]
fn unregistered_endpoint_is_unreachable() {
    common::run(async {
        let connector = Arc::new(connector(rand::random()));
        let proxy = spawn_proxy(connector).await;

        // A valid endpoint hostname, but nobody added it.
        let host = host_for(SecretKey::generate().public());
        let (_, reply) = socks_connect(proxy, &host).await;
        assert_eq!(reply, 0x04);
    });
}

#[test]
fn endpoint_without_addresses_fails_fast() {
    common::run(async {
        for protocol in [Protocol::Dumbpipe, Protocol::Paired, Protocol::Auto] {
            let connector = Arc::new(connector(rand::random()));
            // Registered, but no addresses and no address lookup to find any.
            let host = connector.add(SecretKey::generate().public(), protocol);
            let proxy = spawn_proxy(connector).await;

            let (_, reply) =
                tokio::time::timeout(Duration::from_secs(5), socks_connect(proxy, &host))
                    .await
                    .expect("should fail without waiting for the CONNECT timeout");
            assert_eq!(reply, 0x04, "{protocol:?}");
        }
    });
}

#[test]
fn silent_server_times_out() {
    common::run(async {
        // A socket that never answers, so iroh would keep trying for a minute.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr(silent.local_addr().unwrap());
        for protocol in [Protocol::Dumbpipe, Protocol::Paired, Protocol::Auto] {
            let connector = Arc::new(
                IrohConnector::new(rand::random(), common::local_builder)
                    .dial_timeout(Duration::from_millis(500)),
            );
            let host = connector.add(addr.clone(), protocol);
            let proxy = spawn_proxy(connector.clone()).await;
            let (_, reply) =
                tokio::time::timeout(Duration::from_secs(5), socks_connect(proxy, &host))
                    .await
                    .expect("should give up after the dial timeout");
            assert_eq!(reply, 0x04, "{protocol:?}");
            let probe = tokio::time::timeout(Duration::from_secs(5), connector.probe(addr.id))
                .await
                .expect("probe should give up too");
            assert!(
                matches!(probe, Probe::Unreachable(ref r) if r.contains("no answer")),
                "{probe:?}"
            );
        }
    });
}
