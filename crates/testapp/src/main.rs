//! Spike test app: serves a page that runs the secure-context / transport
//! checks in the browser, plus the endpoints those checks talk to.
//!
//! The page POSTs its results to `/results`, which are logged here, so a run
//! on a device shows up in this process's output.
//!
//! Two more pages for the phone app's UI check: `/dialogs` (every web
//! dialog and a file input) and `/storage` (whether data from an earlier
//! visit survived). They report to `/reports/<name>`, which the runner
//! reads back from `/reports/<name>` (GET, every report so far).

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Multipart, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use futures_util::{Stream, StreamExt, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tracing::info;

const INDEX_HTML: &str = include_str!("../static/index.html");
const APP_JS: &str = include_str!("../static/app.js");
const APP_CSS: &str = include_str!("../static/app.css");
const SW_JS: &str = include_str!("../static/sw.js");
const IMG_PNG: &[u8] = include_bytes!("../static/img.png");
const DIALOGS_HTML: &str = include_str!("../static/dialogs.html");
const STORAGE_HTML: &str = include_str!("../static/storage.html");

#[derive(Parser)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:3000")]
    listen: SocketAddr,
}

#[derive(Default)]
struct AppState {
    beacons: Mutex<HashSet<String>>,
    latest_results: Mutex<Option<Value>>,
    /// For pages loaded without `?other=`: the other origin to use, by
    /// Host. Set by the runner (`POST /other-hosts`) when the browser
    /// opens `/` itself, e.g. from the phone's app list.
    other_hosts: Mutex<HashMap<String, String>>,
    /// Where `/` sends a Host instead of the check page (`POST /landing`),
    /// e.g. `/dialogs`, so the app window opens another page.
    landing: Mutex<HashMap<String, String>>,
    /// Reports from the dialog and storage pages, by name, in order.
    reports: Mutex<HashMap<String, Vec<Value>>>,
}

type Shared = Arc<AppState>;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args = Args::parse();

    let app = Router::new()
        .route("/", get(index))
        .route("/other-hosts", post(set_other_hosts))
        .route("/landing", post(set_landing))
        .route("/dialogs", get(dialogs).post(dialogs))
        .route("/storage", get(|| async { Html(STORAGE_HTML) }))
        .route(
            "/reports/{name}",
            get(get_reports).post(add_report).delete(clear_reports),
        )
        .route(
            "/app.js",
            get(|| async { asset("text/javascript", APP_JS) }),
        )
        .route("/app.css", get(|| async { asset("text/css", APP_CSS) }))
        .route("/sw.js", get(|| async { asset("text/javascript", SW_JS) }))
        .route("/img.png", get(image))
        .route("/sw-ping", get(|| async { "from-network" }))
        .route("/whoami", get(whoami))
        .route("/echo", post(echo).put(echo))
        .route("/upload", post(upload))
        .route("/ws", get(ws))
        .route("/sse", get(sse))
        .route("/set-cookie", get(set_cookie))
        .route("/echo-cookie", get(echo_cookie))
        .route("/beacon", post(beacon))
        .route("/beacon-status", get(beacon_status))
        .route("/results", post(store_results))
        .route("/results/latest", get(latest_results))
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .layer(middleware::from_fn(log_and_no_store))
        .with_state(Shared::default());

    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    info!("testapp listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            tokio::signal::ctrl_c().await.ok();
        })
        .await?;
    Ok(())
}

/// The check page. Without `?other=`, redirects to the landing page set for
/// this host, or adds the other origin set for it, if any.
async fn index(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if query.is_empty()
        && let Some(to) = state.landing.lock().unwrap().get(&host_of(&headers))
    {
        return (StatusCode::FOUND, [(header::LOCATION, to.clone())]).into_response();
    }
    if !query.contains_key("other")
        && let Some(other) = state.other_hosts.lock().unwrap().get(&host_of(&headers))
    {
        let to = format!("/?other={other}");
        return (StatusCode::FOUND, [(header::LOCATION, to)]).into_response();
    }
    Html(INDEX_HTML).into_response()
}

async fn set_other_hosts(
    State(state): State<Shared>,
    Json(hosts): Json<HashMap<String, String>>,
) -> StatusCode {
    *state.other_hosts.lock().unwrap() = hosts;
    StatusCode::NO_CONTENT
}

/// `{host: path}`; an empty path removes the host's landing page.
async fn set_landing(
    State(state): State<Shared>,
    Json(hosts): Json<HashMap<String, String>>,
) -> StatusCode {
    let mut landing = state.landing.lock().unwrap();
    for (host, path) in hosts {
        if path.is_empty() {
            landing.remove(&host);
        } else {
            landing.insert(host, path);
        }
    }
    StatusCode::NO_CONTENT
}

/// The dialogs page. POST too: its repost step submits a form to itself.
async fn dialogs() -> Html<&'static str> {
    Html(DIALOGS_HTML)
}

async fn add_report(
    State(state): State<Shared>,
    axum::extract::Path(name): axum::extract::Path<String>,
    Json(report): Json<Value>,
) -> StatusCode {
    info!(%name, "report {report}");
    state
        .reports
        .lock()
        .unwrap()
        .entry(name)
        .or_default()
        .push(report);
    StatusCode::NO_CONTENT
}

async fn get_reports(
    State(state): State<Shared>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Json<Vec<Value>> {
    Json(
        state
            .reports
            .lock()
            .unwrap()
            .get(&name)
            .cloned()
            .unwrap_or_default(),
    )
}

async fn clear_reports(
    State(state): State<Shared>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> StatusCode {
    state.reports.lock().unwrap().remove(&name);
    StatusCode::NO_CONTENT
}

/// Logs each request with its Host header (what the browser thinks it is
/// talking to) and disables caching so every run hits the network.
async fn log_and_no_store(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("-")
        .to_owned();
    let line = format!("{} {}", req.method(), req.uri());
    let mut res = next.run(req).await;
    info!(%host, status = res.status().as_u16(), "{line}");
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn asset(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, content_type)], body)
}

fn host_of(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

async fn image() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        IMG_PNG,
    )
}

async fn whoami(headers: HeaderMap) -> impl IntoResponse {
    (
        [(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")],
        Json(json!({ "host": host_of(&headers) })),
    )
}

/// Returns the request body unchanged, with the same content type.
async fn echo(headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    ([(header::CONTENT_TYPE, content_type)], body)
}

#[derive(Deserialize)]
struct UploadQuery {
    /// Set by the HTML form check: reply with a page that posts the result
    /// to the parent frame instead of returning JSON.
    #[serde(default)]
    form: bool,
}

/// Summarises a multipart body: text fields verbatim, files as size plus an
/// FNV-1a hash the page can compute too, and a SHA-256 for the runner.
async fn upload(Query(q): Query<UploadQuery>, mut multipart: Multipart) -> Response {
    let mut fields = HashMap::new();
    let mut files = Vec::new();
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        };
        let name = field.name().unwrap_or_default().to_owned();
        let filename = field.file_name().map(str::to_owned);
        let data = match field.bytes().await {
            Ok(data) => data,
            Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        };
        match filename {
            Some(filename) => files.push(json!({
                "field": name,
                "filename": filename,
                "size": data.len(),
                "fnv1a": fnv1a32(&data),
                "sha256": hex::encode(Sha256::digest(&data)),
            })),
            None => {
                fields.insert(name, String::from_utf8_lossy(&data).into_owned());
            }
        }
    }
    let result = json!({ "fields": fields, "files": files });
    if q.form {
        Html(format!(
            "<!doctype html><script>parent.postMessage({{type:'form-result',result:{result}}}, '*')</script>"
        ))
        .into_response()
    } else {
        Json(result).into_response()
    }
}

fn fnv1a32(data: &[u8]) -> u32 {
    data.iter().fold(0x811c9dc5u32, |hash, &b| {
        (hash ^ b as u32).wrapping_mul(0x01000193)
    })
}

async fn ws(upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(echo_socket)
}

async fn echo_socket(mut socket: WebSocket) {
    while let Some(Ok(msg)) = socket.recv().await {
        match msg {
            Message::Text(_) | Message::Binary(_) => {
                if socket.send(msg).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}

async fn sse() -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let events = stream::iter(1..=3).then(|i| async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Ok(Event::default().data(format!("tick {i}")))
    });
    Sse::new(events)
}

#[derive(Deserialize)]
struct ValueQuery {
    v: String,
}

async fn set_cookie(Query(q): Query<ValueQuery>) -> Response {
    if !q.v.chars().all(|c| c.is_ascii_alphanumeric()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let cookie = format!("sec={}; Secure; Path=/; SameSite=Lax", q.v);
    ([(header::SET_COOKIE, cookie)], "ok").into_response()
}

async fn echo_cookie(headers: HeaderMap) -> String {
    headers
        .get(header::COOKIE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

#[derive(Deserialize)]
struct IdQuery {
    id: String,
}

async fn beacon(State(state): State<Shared>, Query(q): Query<IdQuery>) -> StatusCode {
    state.beacons.lock().unwrap().insert(q.id);
    StatusCode::NO_CONTENT
}

async fn beacon_status(State(state): State<Shared>, Query(q): Query<IdQuery>) -> Json<Value> {
    let seen = state.beacons.lock().unwrap().contains(&q.id);
    Json(json!({ "seen": seen }))
}

async fn store_results(State(state): State<Shared>, Json(results): Json<Value>) -> StatusCode {
    let checks = results["checks"].as_array().cloned().unwrap_or_default();
    let failed: Vec<&str> = checks
        .iter()
        .filter(|c| c["ok"] != true)
        .filter_map(|c| c["name"].as_str())
        .collect();
    info!(
        ua = results["userAgent"].as_str().unwrap_or("?"),
        passed = checks.len() - failed.len(),
        failed = ?failed,
        "check results"
    );
    for c in &checks {
        info!(
            "  [{}] {}: {}",
            if c["ok"] == true { "PASS" } else { "FAIL" },
            c["name"].as_str().unwrap_or("?"),
            c["detail"].as_str().unwrap_or("")
        );
    }
    *state.latest_results.lock().unwrap() = Some(results);
    StatusCode::NO_CONTENT
}

async fn latest_results(State(state): State<Shared>) -> Response {
    match state.latest_results.lock().unwrap().clone() {
        Some(results) => Json(results).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
