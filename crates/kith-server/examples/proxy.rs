//! An existing local web app behind Kith: every stream from a paired phone
//! becomes a TCP connection to the app. `kith serve` is this plus a CLI.
//!
//! ```sh
//! cargo run -p kith-server --features qr --example proxy -- 127.0.0.1:3000 ./state
//! ```
//!
//! Scan the QR code with the phone (or paste the link into the app) to add
//! the app. The state directory keeps the server's key and paired phones,
//! so keep it between runs.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use kith_server::iroh::endpoint::presets;
use kith_server::iroh::{Endpoint, protocol};
use kith_server::{FileStore, InviteOptions, KithServer, load_or_create_secret_key, proxy_to_tcp};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let upstream: SocketAddr = args
        .next()
        .context("usage: proxy <upstream address, e.g. 127.0.0.1:3000> [state dir]")?
        .parse()
        .context("upstream address")?;
    let state = PathBuf::from(args.next().unwrap_or("kith-proxy".into()));

    // The key is the app's identity, and with it the phone's browser
    // origin: losing it unpairs every phone.
    let key = load_or_create_secret_key(state.join("secret.key"))?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await?;
    let server = KithServer::new(FileStore::open(state.join("store.json"))?);
    let listener = server.listener().expect("taken once");
    tokio::spawn(proxy_to_tcp(listener, upstream));
    let router = server
        .register(protocol::Router::builder(endpoint.clone()))
        .spawn();

    // Waits until phones can reach the endpoint through its relay.
    let invite = server.invite(&endpoint, InviteOptions::default()).await?;
    eprintln!("{}\n{invite}", invite.qr()?);
    eprintln!("forwarding to {upstream}; ctrl-c to stop");

    tokio::signal::ctrl_c().await?;
    router.shutdown().await?;
    Ok(())
}
