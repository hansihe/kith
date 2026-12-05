//! A minimal axum app served to phones over Kith: no local port, and each
//! request knows which paired phone sent it.
//!
//! ```sh
//! cargo run -p kith-server --features qr --example axum -- ./state
//! ```
//!
//! Scan the QR code with the phone (or paste the link into the app) to add
//! the app; it greets the phone by its id. The state directory keeps the
//! server's key and paired phones, so keep it between runs.

use std::path::PathBuf;

use axum::extract::ConnectInfo;
use axum::routing::get;
use kith_server::iroh::endpoint::presets;
use kith_server::iroh::{Endpoint, protocol};
use kith_server::{
    ClientInfo, FileStore, InviteOptions, KithServer, cross_site_guard, load_or_create_secret_key,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let state = PathBuf::from(std::env::args().nth(1).unwrap_or("kith-axum".into()));

    // The key is the app's identity, and with it the phone's browser
    // origin: losing it unpairs every phone.
    let key = load_or_create_secret_key(state.join("secret.key"))?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await?;
    let server = KithServer::new(FileStore::open(state.join("store.json"))?);
    let router = server
        .register(protocol::Router::builder(endpoint.clone()))
        .spawn();

    // Waits until phones can reach the endpoint through its relay.
    let invite = server.invite(&endpoint, InviteOptions::default()).await?;
    eprintln!("{}\n{invite}", invite.qr()?);

    // The phone's identity comes with every request, like a cookie: refuse
    // those that other sites' pages made (a page the app shows in a frame).
    let app = axum::Router::new()
        .route("/", get(hello))
        .layer(axum::middleware::from_fn(cross_site_guard));
    axum::serve(
        server.listener().expect("taken once"),
        app.into_make_service_with_connect_info::<ClientInfo>(),
    )
    .with_graceful_shutdown(async { tokio::signal::ctrl_c().await.unwrap_or(()) })
    .await?;
    router.shutdown().await?;
    Ok(())
}

async fn hello(ConnectInfo(client): ConnectInfo<ClientInfo>) -> String {
    format!("Hello, phone {}!\n", client.id)
}
