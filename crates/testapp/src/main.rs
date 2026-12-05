//! Test app: serves a page that runs the secure-context / transport
//! checks in the browser, plus the endpoints those checks talk to.
//!
//! The page POSTs its results to `/results`, which are logged here, so a run
//! on a device shows up in this process's output.
//!
//! Two more pages for the phone app's UI check: `/dialogs` (every web
//! dialog and a file input) and `/storage` (whether data from an earlier
//! visit survived). They report to `/reports/<name>`, which the runner
//! reads back from `/reports/<name>` (GET, every report so far). `/nav`
//! is a chain of pages for the app window's back, forward and reload.
//! `/poll` requests `/tick` every 500 ms; the runner reads when each
//! arrived from `/ticks` (GET, by Host; DELETE clears), to measure stalls.
//! `/add-backend?link=` asks Kith to add a backend (`kith.addBackend`) on
//! each click of its button, and reports the answers to
//! `/reports/addbackend`. `/download?name=` answers bytes as an
//! attachment (`?type=` instead: of that type, not as an attachment).
//!
//! Every page links a web app manifest (`/manifest.webmanifest`), which
//! the runner can change per Host (`POST /manifest`).
//!
//! Cross-app requests (check 10): `/xapp.js` makes a page send the same
//! request every way a page can (fetch, forms, frames, WebSockets, workers,
//! redirects, ...) to `/xapp` on a given host, which notes what arrives
//! with its Host; `/xapp-hits?id=` lists that. `/xapp-page` runs them from
//! a page outside `.alt` (the runner opens it on the loopback address).
//!
//! Exposed hosts (check 15): the servers in front also expose this app as
//! `<label>-<server id>.alt`, and `/exposed` there, framed by the check
//! page, sends the same requests at the app and at itself.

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
const POLL_HTML: &str = include_str!("../static/poll.html");
const ADD_BACKEND_HTML: &str = include_str!("../static/add-backend.html");
const XAPP_JS: &str = include_str!("../static/xapp.js");
const XAPP_PAGE_HTML: &str = include_str!("../static/xapp-page.html");
const EXPOSED_HTML: &str = include_str!("../static/exposed.html");
// Plain discs on distinct colours, so a screenshot shows which one is in
// use: the 192 px "any" icon green, the 512 px one blue, the maskable one
// orange (its disc inside the safe zone).
const ICON_192_PNG: &[u8] = include_bytes!("../static/icon-192.png");
const ICON_512_PNG: &[u8] = include_bytes!("../static/icon-512.png");
const MASKABLE_512_PNG: &[u8] = include_bytes!("../static/maskable-512.png");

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
    /// Members merged over the base manifest, by Host (`POST /manifest`).
    manifests: Mutex<HashMap<String, serde_json::Map<String, Value>>>,
    /// When each `/tick` arrived (ms since the Unix epoch), by Host.
    ticks: Mutex<HashMap<String, Vec<u64>>>,
    /// Requests that reached `/xapp` (and `/xapp-ws`): id, Host, vector.
    xapp_hits: Mutex<Vec<Value>>,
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
        .route("/nav", get(nav))
        .route("/poll", get(|| async { Html(POLL_HTML) }))
        .route("/add-backend", get(|| async { Html(ADD_BACKEND_HTML) }))
        .route("/tick", get(tick))
        .route("/ticks", get(get_ticks).delete(clear_ticks))
        .route("/xapp", get(xapp).post(xapp))
        .route("/xapp-ws", get(xapp_ws))
        .route("/xapp-hits", get(xapp_hits))
        .route("/xapp-redirect", get(xapp_redirect))
        .route("/xapp-frame", get(xapp_frame))
        .route(
            "/xapp-worker.js",
            get(|| async { asset("text/javascript", XAPP_WORKER_JS) }),
        )
        .route(
            "/xapp.js",
            get(|| async { asset("text/javascript", XAPP_JS) }),
        )
        .route("/xapp-page", get(|| async { Html(XAPP_PAGE_HTML) }))
        .route("/exposed", get(|| async { Html(EXPOSED_HTML) }))
        .route("/manifest.webmanifest", get(manifest))
        .route("/manifest", post(set_manifest))
        .route("/icon-192.png", get(|| async { png(ICON_192_PNG) }))
        .route("/icon-512.png", get(|| async { png(ICON_512_PNG) }))
        .route("/maskable-512.png", get(|| async { png(MASKABLE_512_PNG) }))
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
        .route(
            "/backend-whoami",
            get(backend_whoami).options(backend_whoami),
        )
        .route("/echo", post(echo).put(echo))
        .route("/upload", post(upload))
        .route("/download", get(download))
        .route("/ws", get(ws))
        .route("/sse", get(sse))
        .route("/set-cookie", get(set_cookie))
        .route("/echo-cookie", get(echo_cookie))
        .route("/beacon", post(beacon))
        .route("/beacon-status", get(beacon_status))
        // Also from other origins (a signed app reports through its
        // backend, as its own origin only serves files).
        .route("/results", post(store_results).options(results_preflight))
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
/// this host, or adds the other origin set for it, if any. `source` (the
/// manifest's start_url adds it) doesn't count as a query here.
async fn index(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(mut query): Query<HashMap<String, String>>,
) -> Response {
    query.remove("source");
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

/// The manifest every page links: [`base_manifest`] with this Host's
/// overrides merged over it.
async fn manifest(State(state): State<Shared>, headers: HeaderMap) -> impl IntoResponse {
    let mut manifest = base_manifest();
    if let Some(overrides) = state.manifests.lock().unwrap().get(&host_of(&headers))
        && let Value::Object(members) = &mut manifest
    {
        for (key, value) in overrides {
            if value.is_null() {
                members.remove(key);
            } else {
                members.insert(key.clone(), value.clone());
            }
        }
    }
    (
        [(header::CONTENT_TYPE, "application/manifest+json")],
        Json(manifest),
    )
}

fn base_manifest() -> Value {
    json!({
        "name": "Kith Check",
        "short_name": "Check",
        "start_url": "/?source=manifest",
        "scope": "/",
        "display": "minimal-ui",
        "orientation": "portrait",
        "theme_color": "#1b5e20",
        "background_color": "#fff3e0",
        "icons": [
            { "src": "/icon-192.png", "sizes": "192x192", "type": "image/png" },
            { "src": "/icon-512.png", "sizes": "512x512", "type": "image/png" },
            {
                "src": "/maskable-512.png",
                "sizes": "512x512",
                "type": "image/png",
                "purpose": "maskable"
            }
        ]
    })
}

/// `{host: {member: value, …} | null}`: members to merge over the base
/// manifest for that Host (a null member removes it), or null to drop the
/// Host's overrides.
async fn set_manifest(
    State(state): State<Shared>,
    Json(hosts): Json<HashMap<String, Option<serde_json::Map<String, Value>>>>,
) -> StatusCode {
    let mut manifests = state.manifests.lock().unwrap();
    for (host, members) in hosts {
        match members {
            Some(members) => manifests.insert(host, members),
            None => manifests.remove(&host),
        };
    }
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct NavQuery {
    #[serde(default)]
    n: u32,
}

/// Page `n` of a chain (title `nav:<n>`): one link filling the window, to
/// page `n + 1`.
async fn nav(Query(q): Query<NavQuery>) -> Html<String> {
    let n = q.n;
    let next = n.saturating_add(1);
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <link rel="manifest" href="/manifest.webmanifest">
  <title>nav:{n}</title>
  <style>
    html, body {{ margin: 0; height: 100%; font: 28px system-ui, sans-serif; }}
    a {{ position: fixed; inset: 0; display: flex; align-items: center;
         justify-content: center; background: #e8f5e9; color: #1b5e20; }}
  </style>
</head>
<body><a href="/nav?n={next}">Page {n}: next</a></body>
</html>
"#
    ))
}

/// One poll from `/poll`: noted with its arrival time.
async fn tick(State(state): State<Shared>, headers: HeaderMap) -> &'static str {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    state
        .ticks
        .lock()
        .unwrap()
        .entry(host_of(&headers))
        .or_default()
        .push(now);
    "tick"
}

async fn get_ticks(State(state): State<Shared>) -> Json<HashMap<String, Vec<u64>>> {
    Json(state.ticks.lock().unwrap().clone())
}

async fn clear_ticks(State(state): State<Shared>) -> StatusCode {
    state.ticks.lock().unwrap().clear();
    StatusCode::NO_CONTENT
}

fn png(bytes: &'static [u8]) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "image/png")], bytes)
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

/// Check 13: what a backend answers its app's page, cross-origin. Allows
/// the requesting origin with credentials (as a backend that serves that
/// app would), and answers preflights.
async fn backend_whoami(headers: HeaderMap, method: axum::http::Method) -> Response {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let cors = [
        (
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_str(&origin).unwrap_or(HeaderValue::from_static("null")),
        ),
        (
            header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        ),
        (
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("x-kith-check"),
        ),
        (header::VARY, HeaderValue::from_static("Origin")),
    ];
    if method == axum::http::Method::OPTIONS {
        return (StatusCode::NO_CONTENT, cors).into_response();
    }
    let check = headers
        .get("x-kith-check")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    (
        cors,
        Json(json!({ "host": host_of(&headers), "origin": origin, "check": check })),
    )
        .into_response()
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
#[derive(Deserialize)]
struct DownloadQuery {
    name: Option<String>,
    #[serde(default = "default_download_size")]
    size: usize,
    /// The Content-Type, without Content-Disposition: what a browser
    /// can't show it saves.
    #[serde(rename = "type")]
    content_type: Option<String>,
}

fn default_download_size() -> usize {
    100_000
}

/// `size` bytes (`i % 251` each), as an attachment named `name`, or with
/// the Content-Type `type` and no Content-Disposition.
async fn download(Query(q): Query<DownloadQuery>) -> Response {
    let body: Vec<u8> = (0..q.size.min(64 << 20)).map(|i| (i % 251) as u8).collect();
    let mut headers = HeaderMap::new();
    let content_type = q
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    if let Ok(value) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    if q.content_type.is_none() {
        let name = q
            .name
            .as_deref()
            .unwrap_or("download.bin")
            .replace(['"', '\\'], "_");
        if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    (headers, body).into_response()
}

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

#[derive(Deserialize)]
struct SseQuery {
    /// Seconds to keep the stream open after its first event, instead of
    /// three ticks and done (check 12's long-lived streams).
    hold: Option<u64>,
}

async fn sse(Query(q): Query<SseQuery>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let events = match q.hold {
        Some(hold) => stream::iter(0..2)
            .then(move |i| async move {
                if i == 1 {
                    tokio::time::sleep(Duration::from_secs(hold)).await;
                }
                Ok(Event::default().data(if i == 0 { "open" } else { "done" }))
            })
            .boxed(),
        None => stream::iter(1..=3)
            .then(|i| async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(Event::default().data(format!("tick {i}")))
            })
            .boxed(),
    };
    Sse::new(events)
}

/// A dedicated worker that fetches the URL it is sent (check 10).
const XAPP_WORKER_JS: &str =
    "onmessage = (e) => fetch(e.data, { mode: \"no-cors\" }).catch(() => {});\n";

#[derive(Deserialize)]
struct XappQuery {
    #[serde(default)]
    id: String,
    #[serde(default)]
    v: String,
    /// What to answer with: `img`, `script`, `css`, `sse`, `html`; else text.
    #[serde(default, rename = "as")]
    kind: String,
}

/// A cross-app check request got here: noted, then answered with what the
/// vector expects, so nothing on the page errors because of the answer.
async fn xapp(
    State(state): State<Shared>,
    headers: HeaderMap,
    method: axum::http::Method,
    Query(q): Query<XappQuery>,
) -> Response {
    note_xapp(&state, &headers, &q.id, &q.v, method.as_str());
    match q.kind.as_str() {
        "img" => png(IMG_PNG).into_response(),
        "script" => asset("text/javascript", "// xapp\n").into_response(),
        "css" => asset("text/css", "/* xapp */\n").into_response(),
        "sse" => Sse::new(stream::iter([Ok::<_, Infallible>(
            Event::default().data("xapp"),
        )]))
        .into_response(),
        "html" => Html("<!doctype html><title>xapp</title>").into_response(),
        _ => "xapp".into_response(),
    }
}

async fn xapp_ws(
    State(state): State<Shared>,
    headers: HeaderMap,
    Query(q): Query<XappQuery>,
    upgrade: WebSocketUpgrade,
) -> Response {
    note_xapp(&state, &headers, &q.id, &q.v, "GET");
    upgrade.on_upgrade(echo_socket)
}

fn note_xapp(state: &AppState, headers: &HeaderMap, id: &str, v: &str, method: &str) {
    let host = host_of(headers);
    // What kith_server::cross_site_guard decides by (check 15).
    let site = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    info!(%host, id, v, method, site, "xapp request arrived");
    state
        .xapp_hits
        .lock()
        .unwrap()
        .push(json!({ "id": id, "host": host, "v": v, "method": method, "site": site }));
}

async fn xapp_hits(State(state): State<Shared>, Query(q): Query<IdQuery>) -> Json<Vec<Value>> {
    let hits = state.xapp_hits.lock().unwrap();
    Json(hits.iter().filter(|h| h["id"] == q.id).cloned().collect())
}

#[derive(Deserialize)]
struct ToQuery {
    to: String,
}

/// A redirect to anywhere: an app's own server sending a subresource on to
/// another app.
async fn xapp_redirect(Query(q): Query<ToQuery>) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, q.to)]).into_response()
}

#[derive(Deserialize)]
struct UrlQuery {
    url: String,
}

/// A frame of the page's own origin that fetches `url`.
async fn xapp_frame(Query(q): Query<UrlQuery>) -> Html<String> {
    let url = serde_json::to_string(&q.url).unwrap_or_default();
    Html(format!(
        "<!doctype html><title>xapp frame</title>\
         <script>fetch({url}, {{ mode: \"no-cors\" }}).catch(() => {{}});</script>"
    ))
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

/// CORS for a report from another origin (`Origin` reflected).
fn results_cors(headers: &HeaderMap) -> [(header::HeaderName, HeaderValue); 3] {
    let origin = headers
        .get(header::ORIGIN)
        .cloned()
        .unwrap_or(HeaderValue::from_static("null"));
    [
        (header::ACCESS_CONTROL_ALLOW_ORIGIN, origin),
        (
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type"),
        ),
        (header::VARY, HeaderValue::from_static("Origin")),
    ]
}

async fn results_preflight(headers: HeaderMap) -> Response {
    (StatusCode::NO_CONTENT, results_cors(&headers)).into_response()
}

async fn store_results(
    State(state): State<Shared>,
    headers: HeaderMap,
    Json(results): Json<Value>,
) -> Response {
    let cors = results_cors(&headers);
    (cors, record_results(&state, results)).into_response()
}

fn record_results(state: &AppState, results: Value) -> StatusCode {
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
