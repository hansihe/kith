//! The SOCKS server alone, in front of plain TCP.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tunnel_core::{Auth, BoxStream, ConnectError, Connector, Credentials, Password, SocksServer};

/// Connects mapped hostnames straight to a local TCP address, ignoring the
/// requested port.
#[derive(Default)]
struct DirectConnector {
    hosts: HashMap<String, SocketAddr>,
}

#[async_trait]
impl Connector for DirectConnector {
    async fn connect(&self, host: &str, _port: u16) -> Result<BoxStream, ConnectError> {
        let addr = self
            .hosts
            .get(host)
            .ok_or_else(|| ConnectError::UnknownHost(host.to_owned()))?;
        let stream = TcpStream::connect(addr)
            .await
            .map_err(|e| ConnectError::Other(e.into()))?;
        Ok(Box::new(stream))
    }
}

/// Upstream that reads until EOF, then replies with what it got prefixed by
/// "got:". Only works if the client's half-close reaches it.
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

async fn spawn_proxy(auth: Auth) -> SocketAddr {
    let upstream = spawn_upstream().await;
    let mut connector = DirectConnector::default();
    for host in ["myapp.alt", "b1.myapp.alt", "other.alt", "b1.other.alt"] {
        connector.hosts.insert(host.into(), upstream);
    }
    let connector = Arc::new(connector);
    let server = SocksServer::bind("127.0.0.1:0".parse().unwrap(), auth, connector)
        .await
        .unwrap();
    let addr = server.local_addr().unwrap();
    tokio::spawn(server.serve());
    addr
}

fn creds() -> Credentials {
    Credentials {
        username: "user".into(),
        password: "secret".into(),
    }
}

fn connect_request(host: &str, port: u16) -> Vec<u8> {
    let mut req = vec![0x05, 0x01, 0x00, 0x03, host.len() as u8];
    req.extend_from_slice(host.as_bytes());
    req.extend_from_slice(&port.to_be_bytes());
    req
}

async fn read_reply(s: &mut TcpStream) -> u8 {
    let mut reply = [0; 10];
    s.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply[0], 0x05);
    reply[1]
}

/// Negotiates user/pass auth and returns the auth status byte.
async fn authenticate(s: &mut TcpStream, user: &str, pass: &str) -> u8 {
    s.write_all(&[0x05, 0x02, 0x00, 0x02]).await.unwrap();
    let mut method = [0; 2];
    s.read_exact(&mut method).await.unwrap();
    assert_eq!(method, [0x05, 0x02]);

    let mut msg = vec![0x01, user.len() as u8];
    msg.extend_from_slice(user.as_bytes());
    msg.push(pass.len() as u8);
    msg.extend_from_slice(pass.as_bytes());
    s.write_all(&msg).await.unwrap();
    let mut status = [0; 2];
    s.read_exact(&mut status).await.unwrap();
    status[1]
}

#[test]
fn connect_with_auth_and_half_close() {
    common::run(async {
        let proxy = spawn_proxy(Auth::Fixed(creds())).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        assert_eq!(authenticate(&mut s, "user", "secret").await, 0x00);

        s.write_all(&connect_request("MyApp.alt.", 80))
            .await
            .unwrap();
        assert_eq!(read_reply(&mut s).await, 0x00);

        // Large enough to need several reads on both sides.
        let body: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
        s.write_all(&body).await.unwrap();
        s.shutdown().await.unwrap();

        let mut response = Vec::new();
        s.read_to_end(&mut response).await.unwrap();
        assert_eq!(&response[..4], b"got:");
        assert!(response[4..] == body[..], "body corrupted in transit");
    });
}

#[test]
fn wrong_password_is_rejected() {
    common::run(async {
        let proxy = spawn_proxy(Auth::Fixed(creds())).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        assert_eq!(authenticate(&mut s, "user", "wrong").await, 0x01);
    });
}

#[test]
fn no_auth_offer_is_rejected_when_auth_required() {
    common::run(async {
        let proxy = spawn_proxy(Auth::Fixed(creds())).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut method = [0; 2];
        s.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [0x05, 0xff]);
    });
}

#[test]
fn unknown_host_is_unreachable() {
    common::run(async {
        let proxy = spawn_proxy(Auth::None).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut method = [0; 2];
        s.read_exact(&mut method).await.unwrap();
        assert_eq!(method, [0x05, 0x00]);

        s.write_all(&connect_request("nope.alt", 80)).await.unwrap();
        assert_eq!(read_reply(&mut s).await, 0x04);
    });
}

#[test]
fn ip_address_requests_are_rejected() {
    common::run(async {
        let proxy = spawn_proxy(Auth::None).await;
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut method = [0; 2];
        s.read_exact(&mut method).await.unwrap();

        s.write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0, 80])
            .await
            .unwrap();
        assert_eq!(read_reply(&mut s).await, 0x08);
    });
}

/// CONNECT through an [`Auth::PerApp`] proxy as `user`; the reply code.
async fn connect_as(proxy: SocketAddr, user: &str, password: &str, host: &str) -> u8 {
    let mut s = TcpStream::connect(proxy).await.unwrap();
    if authenticate(&mut s, user, password).await != 0x00 {
        return 0xff;
    }
    s.write_all(&connect_request(host, 80)).await.unwrap();
    read_reply(&mut s).await
}

#[test]
fn per_app_usernames_reach_their_own_app_only() {
    common::run(async {
        let proxy = spawn_proxy(Auth::PerApp(Password("secret".into()))).await;
        // The app's own host and its backends, whatever the case.
        for (user, host) in [
            ("myapp.alt", "myapp.alt"),
            ("myapp.alt", "b1.myapp.alt"),
            ("MyApp.alt.", "B1.MyApp.alt"),
            ("other.alt", "b1.other.alt"),
        ] {
            assert_eq!(
                connect_as(proxy, user, "secret", host).await,
                0x00,
                "{user} → {host}"
            );
        }
        // Another app, another app's backend, or a username that names no
        // app: not allowed, before anything is dialled.
        for (user, host) in [
            ("myapp.alt", "other.alt"),
            ("myapp.alt", "b1.other.alt"),
            ("b1.myapp.alt", "b1.myapp.alt"),
            ("127.0.0.1", "myapp.alt"),
            ("", "myapp.alt"),
        ] {
            assert_eq!(
                connect_as(proxy, user, "secret", host).await,
                0x02,
                "{user} → {host}"
            );
        }
        // The password still has to be right.
        assert_eq!(
            connect_as(proxy, "myapp.alt", "wrong", "myapp.alt").await,
            0xff
        );
    });
}

mod https {
    use rustls::pki_types::{CertificateDer, ServerName};
    use tokio_rustls::TlsConnector;
    use tunnel_core::LocalCa;

    use super::*;

    async fn spawn_https_proxy() -> (SocketAddr, Arc<LocalCa>) {
        let upstream = spawn_upstream().await;
        let mut connector = DirectConnector::default();
        connector.hosts.insert("myapp.alt".into(), upstream);
        connector.hosts.insert("example.com".into(), upstream);
        let ca = Arc::new(LocalCa::new().unwrap());
        let server = SocksServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            Auth::None,
            Arc::new(connector),
        )
        .await
        .unwrap()
        .with_tls(ca.clone());
        let addr = server.local_addr().unwrap();
        tokio::spawn(server.serve());
        (addr, ca)
    }

    async fn connect(proxy: SocketAddr, host: &str, port: u16) -> (TcpStream, u8) {
        let mut s = TcpStream::connect(proxy).await.unwrap();
        s.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut method = [0; 2];
        s.read_exact(&mut method).await.unwrap();
        s.write_all(&connect_request(host, port)).await.unwrap();
        let reply = read_reply(&mut s).await;
        (s, reply)
    }

    fn client(ca: &LocalCa) -> TlsConnector {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(ca.der().to_vec())).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        TlsConnector::from(Arc::new(config))
    }

    #[test]
    fn https_ends_here_and_the_connector_gets_plain_bytes() {
        common::run(async {
            let (proxy, ca) = spawn_https_proxy().await;
            let (s, reply) = connect(proxy, "MyApp.alt", 443).await;
            assert_eq!(reply, 0x00);
            let name = ServerName::try_from("myapp.alt").unwrap();
            let mut tls = client(&ca).connect(name, s).await.unwrap();
            assert_eq!(tls.get_ref().1.alpn_protocol(), None);
            tls.write_all(b"hello").await.unwrap();
            tls.shutdown().await.unwrap();
            let mut response = Vec::new();
            tls.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"got:hello");
        });
    }

    #[test]
    fn only_port_443_and_alt_hosts() {
        common::run(async {
            let (proxy, _) = spawn_https_proxy().await;
            // Plain http would be a second origin for the same app.
            assert_eq!(connect(proxy, "myapp.alt", 80).await.1, 0x02);
            // No certificate outside .alt, whatever the connector knows.
            assert_eq!(connect(proxy, "example.com", 443).await.1, 0x02);
        });
    }
}
