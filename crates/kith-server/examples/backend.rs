//! An axum server that other apps' pages use as a backend
//! (`https://<this server>.<app>.alt`), with what that takes: CORS for the
//! app's origin, and `Origin` checked on state-changing requests.
//!
//! ```sh
//! cargo run -p kith-server --features qr --example backend -- ./state-backend
//! ```
//!
//! On the phone, an app's page adds it with `kith.addBackend(link)` (or the
//! user does, from the app's menu: Servers), then calls
//! `fetch(backend.url + "/count", { method: "POST", credentials: "include" })`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use kith_server::iroh::endpoint::presets;
use kith_server::iroh::{Endpoint, EndpointId, protocol};
use kith_server::{
    ClientInfo, FileStore, InviteOptions, KithServer, cross_site_guard, load_or_create_secret_key,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let state = PathBuf::from(std::env::args().nth(1).unwrap_or("kith-backend".into()));
    let key = load_or_create_secret_key(state.join("secret.key"))?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await?;
    let server = KithServer::new(FileStore::open(state.join("store.json"))?);
    let router = server
        .register(protocol::Router::builder(endpoint.clone()))
        .spawn();

    let invite = server.invite(&endpoint, InviteOptions::default()).await?;
    eprintln!("{}\n{invite}", invite.qr()?);

    let counter = Arc::new(AtomicU64::new(0));
    let app = axum::Router::new()
        .route("/count", get(count).post(increment))
        .with_state(counter)
        .layer(middleware::from_fn_with_state(endpoint.id(), origins))
        // First: requests whose Origin isn't the app's never get further,
        // also those `origins` lets through as safe (a WebSocket handshake
        // is a GET).
        .layer(middleware::from_fn(cross_site_guard));
    axum::serve(
        server.listener().expect("taken once"),
        app.into_make_service_with_connect_info::<ClientInfo>(),
    )
    .with_graceful_shutdown(async { tokio::signal::ctrl_c().await.unwrap_or(()) })
    .await?;
    router.shutdown().await?;
    Ok(())
}

/// The origin of the pages a request may come from: the app this server
/// is a backend of (`https://<from>.alt`), or this server's own pages
/// (`https://<id>.alt`) when it is an app itself.
fn page_origin(own: EndpointId, client: &ClientInfo) -> String {
    format!("https://{}.alt", client.from.unwrap_or(own).to_z32())
}

/// CORS for the calling app's origin, and a CSRF check: the phone's
/// identity comes with every request, like a cookie, so a state-changing
/// request must come from that app's pages. A backend's requests are
/// same-site, not same-origin (`Sec-Fetch-Site: same-site`): compare
/// `Origin` instead.
async fn origins(
    State(own): State<EndpointId>,
    ConnectInfo(client): ConnectInfo<ClientInfo>,
    req: Request,
    next: Next,
) -> Response {
    let allowed = page_origin(own, &client);
    let origin = req.headers().get(header::ORIGIN).cloned();
    let from_app = origin
        .as_ref()
        .is_some_and(|o| o.as_bytes() == allowed.as_bytes());
    let safe = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !safe && !from_app {
        return (StatusCode::FORBIDDEN, "Not from this app's pages.\n").into_response();
    }
    // A preflight, for requests with a body type or headers that need one.
    let mut res = if req.method() == Method::OPTIONS && from_app {
        let mut res = StatusCode::NO_CONTENT.into_response();
        let h = res.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, DELETE"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        res
    } else {
        next.run(req).await
    };
    let h = res.headers_mut();
    if let (true, Some(origin)) = (from_app && client.from.is_some(), origin) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        h.insert(
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
    h.append(header::VARY, HeaderValue::from_static("Origin"));
    res
}

async fn count(State(n): State<Arc<AtomicU64>>, headers: HeaderMap) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("?");
    format!("{} (asked at {host})\n", n.load(Ordering::Relaxed))
}

async fn increment(
    State(n): State<Arc<AtomicU64>>,
    ConnectInfo(client): ConnectInfo<ClientInfo>,
) -> String {
    let now = n.fetch_add(1, Ordering::Relaxed) + 1;
    format!("{now}, from phone {}\n", client.id.fmt_short())
}
