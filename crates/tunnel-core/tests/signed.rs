//! Signed apps end to end, from a local HTTP source or a `.kith` bundle:
//! installing, serving, updating, and what is refused.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tunnel_core::iroh::{PublicKey, SecretKey};
use tunnel_core::kith_proto::{AppLink, FileEntry, Manifest, SignedManifest};
use tunnel_core::{
    BundleAdded, CheckOutcome, FailureKind, SignedAppError, SignedApps, UpdateCheck, bundle,
    host_for,
};

/// A static host: paths to bytes, changed by the test. Answers with an
/// `ETag` (the body's hash) and `304` to a matching `If-None-Match`, a
/// single `Range` with a `206` (unless `ranges` is off) but a suffix range
/// (`bytes=-n`) with a `501` as GitHub's release files do, and redirects
/// the paths in `redirects`.
struct Source {
    port: u16,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    redirects: Arc<Mutex<HashMap<String, String>>>,
    ranges: Arc<AtomicBool>,
    hits: Arc<Mutex<Vec<String>>>,
    /// Every request's path, status and body length.
    log: Arc<Mutex<Vec<(String, u16, usize)>>>,
    task: tokio::task::JoinHandle<()>,
}

/// The bytes of `len` that a `Range` header asks for: `bytes=a-b` or
/// `bytes=a-`.
fn range_of(value: &str, len: usize) -> Option<std::ops::Range<usize>> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let first: usize = first.parse().ok()?;
    let end = if last.is_empty() {
        len
    } else {
        (last.parse::<usize>().ok()? + 1).min(len)
    };
    (first < end).then_some(first..end)
}

impl Source {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let redirects: Arc<Mutex<HashMap<String, String>>> = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let log: Arc<Mutex<Vec<(String, u16, usize)>>> = Arc::default();
        let ranges = Arc::new(AtomicBool::new(true));
        let (f, r, h, l, rg) = (
            files.clone(),
            redirects.clone(),
            hits.clone(),
            log.clone(),
            ranges.clone(),
        );
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (f, r, h, l, rg) = (f.clone(), r.clone(), h.clone(), l.clone(), rg.clone());
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req: Request<_>| {
                        let path = percent_encoding::percent_decode_str(req.uri().path())
                            .decode_utf8()
                            .unwrap()
                            .into_owned();
                        h.lock().unwrap().push(path.clone());
                        let body = f.lock().unwrap().get(&path).cloned();
                        let redirect = r.lock().unwrap().get(&path).cloned();
                        let header = |name| {
                            req.headers()
                                .get(name)
                                .map(|v: &hyper::header::HeaderValue| {
                                    v.to_str().unwrap().to_owned()
                                })
                        };
                        let if_none_match = header("if-none-match");
                        let range = header("range").filter(|_| rg.load(Ordering::Relaxed));
                        let mut res = Response::new(Full::new(Bytes::new()));
                        let mut sent = 0;
                        if let Some(to) = redirect {
                            *res.status_mut() = StatusCode::FOUND;
                            res.headers_mut().insert("location", to.parse().unwrap());
                        } else if let Some(b) = body {
                            let etag = format!("\"{}\"", FileEntry::of(&b).hex());
                            if if_none_match.as_deref() == Some(&etag) {
                                *res.status_mut() = StatusCode::NOT_MODIFIED;
                            } else if let Some(range) = range {
                                match range_of(&range, b.len()) {
                                    None => *res.status_mut() = StatusCode::NOT_IMPLEMENTED,
                                    Some(r) => {
                                        let content_range =
                                            format!("bytes {}-{}/{}", r.start, r.end - 1, b.len());
                                        *res.status_mut() = StatusCode::PARTIAL_CONTENT;
                                        res.headers_mut().insert(
                                            "content-range",
                                            content_range.parse().unwrap(),
                                        );
                                        sent = r.len();
                                        *res.body_mut() = Full::new(Bytes::copy_from_slice(&b[r]));
                                    }
                                }
                            } else {
                                sent = b.len();
                                *res.body_mut() = Full::new(Bytes::from(b));
                            }
                            res.headers_mut().insert("etag", etag.parse().unwrap());
                        } else {
                            *res.status_mut() = StatusCode::NOT_FOUND;
                        }
                        l.lock().unwrap().push((path, res.status().as_u16(), sent));
                        async move { Ok::<_, Infallible>(res) }
                    });
                    hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                        .ok();
                });
            }
        });
        Self {
            port,
            files,
            redirects,
            ranges,
            hits,
            log,
            task,
        }
    }

    fn link(&self, key: PublicKey) -> AppLink {
        self.link_at(key, "/app")
    }

    fn link_at(&self, key: PublicKey, prefix: &str) -> AppLink {
        AppLink::new(key, &self.url(prefix)).unwrap()
    }

    fn url(&self, prefix: &str) -> String {
        format!("http://127.0.0.1:{}{prefix}/", self.port)
    }

    /// Publishes a release under `prefix` as GitHub would: the manifest
    /// (naming `notes.kith` and declaring `source`) and the bundle, both
    /// flat.
    fn release(
        &self,
        dir: &Path,
        prefix: &str,
        key: &SecretKey,
        version: u64,
        source: Option<String>,
        files: &[(&str, &[u8])],
    ) -> SignedManifest {
        let manifest = Manifest {
            version,
            source,
            bundle: Some("notes.kith".into()),
            files: files
                .iter()
                .map(|(p, b)| (p.to_string(), FileEntry::of(b)))
                .collect(),
            ..Default::default()
        };
        let (signed, bundle) = bundle_of(dir, key, manifest, files);
        let mut stored = self.files.lock().unwrap();
        stored.insert(
            format!("{prefix}/notes.kith"),
            std::fs::read(bundle).unwrap(),
        );
        stored.insert(
            format!("{prefix}/kith.manifest"),
            signed.as_bytes().to_vec(),
        );
        signed
    }

    /// Statuses of the requests for `path` since the last call (of this
    /// or [`Self::requests`]).
    fn statuses(&self, path: &str) -> Vec<u16> {
        self.requests(path).into_iter().map(|(s, _)| s).collect()
    }

    /// Statuses and body lengths of the requests for `path` since the last
    /// call.
    fn requests(&self, path: &str) -> Vec<(u16, usize)> {
        let mut log = self.log.lock().unwrap();
        let got = log
            .iter()
            .filter(|(p, ..)| p == path)
            .map(|(_, s, n)| (*s, *n))
            .collect();
        log.clear();
        got
    }

    /// Uploads the files, then a manifest for them.
    fn publish(&self, key: &SecretKey, version: u64, files: &[(&str, &[u8])]) -> SignedManifest {
        let manifest = Manifest {
            version,
            fallback: Some("/index.html".into()),
            files: files
                .iter()
                .map(|(p, b)| (p.to_string(), FileEntry::of(b)))
                .collect(),
            ..Default::default()
        };
        let signed = SignedManifest::sign(key, manifest).unwrap();
        let mut stored = self.files.lock().unwrap();
        for (path, bytes) in files {
            stored.insert(format!("/app{path}"), bytes.to_vec());
        }
        stored.insert("/app/kith.manifest".into(), signed.as_bytes().to_vec());
        signed
    }

    fn put(&self, path: &str, bytes: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(format!("/app{path}"), bytes.to_vec());
    }

    fn take_hits(&self) -> Vec<String> {
        std::mem::take(&mut self.hits.lock().unwrap())
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Got {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Got {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .map(|v| v.to_str().unwrap())
            .unwrap_or("")
    }
}

/// A page load, a subresource and a frame, as Gecko marks them.
const PAGE: &[(&str, &str)] = &[
    ("sec-fetch-mode", "navigate"),
    ("sec-fetch-dest", "document"),
];
const FRAME: &[(&str, &str)] = &[("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")];
const SUB: &[(&str, &str)] = &[("sec-fetch-mode", "no-cors"), ("sec-fetch-dest", "script")];

async fn request(
    apps: &Arc<SignedApps>,
    key: PublicKey,
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
) -> Got {
    let stream = apps.connect(key).expect("added");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", host_for(key));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = sender
        .send_request(req.body(Empty::<Bytes>::new()).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    Got {
        status: parts.status,
        headers: parts.headers,
        body: body.collect().await.unwrap().to_bytes().to_vec(),
    }
}

async fn get(apps: &Arc<SignedApps>, key: PublicKey, path: &str, headers: &[(&str, &str)]) -> Got {
    request(apps, key, Method::GET, path, headers).await
}

const V1: &[(&str, &[u8])] = &[
    ("/index.html", b"<p>v1"),
    ("/app.js", b"console.log(1)"),
    ("/same.css", b"p{}"),
    ("/docs/index.html", b"docs"),
    ("/a b.txt", b"spaced"),
];

#[tokio::test]
async fn installs_verifies_and_serves() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let signed = source.publish(&key, 1, V1);
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());

    let host = apps.add(&source.link(id)).await.unwrap();
    assert_eq!(host, host_for(id));
    assert_eq!(apps.hosts(), vec![host]);
    assert_eq!(apps.info(id).unwrap().version, 1);

    let page = get(&apps, id, "/", PAGE).await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.text(), "<p>v1");
    assert_eq!(page.header("content-type"), "text/html; charset=utf-8");
    assert_eq!(page.header("cache-control"), "no-cache");
    let etag = page.header("etag").to_owned();
    assert_eq!(etag, format!("\"{}\"", FileEntry::of(b"<p>v1").hex()));

    let js = get(&apps, id, "/app.js?v=7", SUB).await;
    assert_eq!(js.text(), "console.log(1)");
    assert_eq!(js.header("content-type"), "text/javascript; charset=utf-8");
    assert_eq!(js.header("x-content-type-options"), "nosniff");
    assert_eq!(get(&apps, id, "/docs/", SUB).await.text(), "docs");
    assert_eq!(get(&apps, id, "/a%20b.txt", SUB).await.text(), "spaced");

    let cached = get(&apps, id, "/index.html", &[("if-none-match", &etag)]).await;
    assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
    assert!(cached.body.is_empty());

    // Unlisted: the fallback for navigations, 404 otherwise.
    let route = get(&apps, id, "/notes/7", PAGE).await;
    assert_eq!((route.status, route.text()), (StatusCode::OK, "<p>v1"));
    assert_eq!(get(&apps, id, "/notes/7", FRAME).await.text(), "<p>v1");
    assert_eq!(
        get(&apps, id, "/notes/7", SUB).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&apps, id, "/docs", SUB).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&apps, id, "/../x", SUB).await.status,
        StatusCode::NOT_FOUND
    );

    let manifest = get(&apps, id, "/kith.manifest", SUB).await;
    assert_eq!(manifest.body, signed.as_bytes());

    let head = request(&apps, id, Method::HEAD, "/app.js", SUB).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.header("content-length"), "14");
    assert!(head.body.is_empty());
    let post = request(&apps, id, Method::POST, "/app.js", SUB).await;
    assert_eq!(post.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(post.header("allow"), "GET, HEAD");

    // Several requests on one connection.
    let stream = apps.connect(id).unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    for path in ["/app.js", "/same.css", "/nope"] {
        let res = sender
            .send_request(
                Request::get(path)
                    .header("host", host_for(id))
                    .body(Empty::<Bytes>::new())
                    .unwrap(),
            )
            .await
            .unwrap();
        res.into_body().collect().await.unwrap();
    }

    assert!(apps.connect(SecretKey::generate().public()).is_none());
}

#[tokio::test]
async fn refuses_other_keys_and_bad_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());

    // Signed by someone else.
    let other = SecretKey::generate();
    source.publish(&other, 1, V1);
    let err = apps.add(&source.link(key.public())).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Manifest { .. }), "{err}");

    // A file that doesn't match its hash.
    source.publish(&key, 1, V1);
    source.put("/app.js", b"evil()");
    let err = apps.add(&source.link(key.public())).await.unwrap_err();
    assert!(
        matches!(err, SignedAppError::Hash { ref path } if path == "/app.js"),
        "{err}"
    );

    // A file that isn't uploaded yet.
    source.files.lock().unwrap().remove("/app/app.js");
    let err = apps.add(&source.link(key.public())).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Fetch { .. }), "{err}");

    // No manifest at all.
    source.files.lock().unwrap().clear();
    let err = apps.add(&source.link(key.public())).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Fetch { .. }), "{err}");
    assert!(apps.hosts().is_empty());
    assert!(!apps.contains(key.public()));

    // Once it's all there, it installs. (A failed file cancels the other
    // fetches, so which ones were kept varies.)
    source.publish(&key, 1, V1);
    apps.add(&source.link(key.public())).await.unwrap();
    assert!(apps.contains(key.public()));
}

#[tokio::test]
async fn loads_from_disk_without_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let key = SecretKey::generate();
    let link = {
        let source = Source::start().await;
        source.publish(&key, 1, V1);
        let apps = SignedApps::new(dir.path()).unwrap();
        apps.add(&source.link(key.public())).await.unwrap();
        source.link(key.public())
    };
    // The source is gone; a new process still has the app.
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());
    apps.add(&link).await.unwrap();
    assert_eq!(get(&apps, key.public(), "/", PAGE).await.text(), "<p>v1");
    // The update check that page load started fails quietly.
    let err = apps.check_update(key.public()).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Fetch { .. }), "{err}");
    assert_eq!(apps.info(key.public()).unwrap().version, 1);

    // A stored file gone missing: installed again from the source.
    let files = dir.path().join(key.public().to_z32()).join("files");
    std::fs::remove_file(files.join(FileEntry::of(b"p{}").hex())).unwrap();
    let apps = SignedApps::new(dir.path()).unwrap();
    assert!(matches!(
        apps.add(&link).await,
        Err(SignedAppError::Fetch { .. })
    ));
}

#[tokio::test]
async fn updates_apply_at_the_next_page_load() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    source.publish(&key, 5, V1);
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());
    apps.add(&source.link(id)).await.unwrap();

    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::UpToDate { version: 5 }
    );
    // Older versions are ignored, not errors.
    source.publish(&key, 4, &[("/index.html", b"<p>v0")]);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::UpToDate { version: 5 }
    );

    let v2: &[(&str, &[u8])] = &[
        ("/index.html", b"<p>v2"),
        ("/app2.js", b"console.log(2)"),
        ("/same.css", b"p{}"),
    ];
    source.publish(&key, 6, v2);
    source.take_hits();
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 6 }
    );
    let hits = source.take_hits();
    assert!(
        !hits.contains(&"/app/same.css".to_owned()),
        "unchanged: {hits:?}"
    );
    let info = apps.info(id).unwrap();
    assert_eq!((info.version, info.staged), (5, Some(6)));
    assert_eq!(
        info.last_check.unwrap().outcome,
        CheckOutcome::Staged { version: 6 }
    );

    // Until a page load, the old version: subresources and frames don't
    // switch.
    assert_eq!(get(&apps, id, "/", SUB).await.text(), "<p>v1");
    assert_eq!(get(&apps, id, "/", FRAME).await.text(), "<p>v1");
    assert_eq!(get(&apps, id, "/app.js", SUB).await.status, StatusCode::OK);

    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v2");
    assert_eq!(get(&apps, id, "/app2.js", SUB).await.status, StatusCode::OK);
    assert_eq!(
        get(&apps, id, "/app.js", SUB).await.status,
        StatusCode::NOT_FOUND
    );
    let info = apps.info(id).unwrap();
    assert_eq!((info.version, info.staged), (6, None));

    // The old version's own files are deleted.
    let files = dir.path().join(id.to_z32()).join("files");
    let gone = files.join(FileEntry::of(b"console.log(1)").hex());
    for _ in 0..100 {
        if !gone.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(!gone.exists());
    assert!(files.join(FileEntry::of(b"p{}").hex()).exists());

    // A restart keeps the applied version.
    drop(apps);
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());
    apps.add(&source.link(id)).await.unwrap();
    assert_eq!(apps.info(id).unwrap().version, 6);

    // A staged version survives a restart too, and applies on the first
    // page load.
    source.publish(&key, 7, &[("/index.html", b"<p>v3")]);
    apps.check_update(id).await.unwrap();
    drop(apps);
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());
    apps.add(&source.link(id)).await.unwrap();
    assert_eq!(apps.info(id).unwrap().staged, Some(7));
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v3");
}

#[tokio::test]
async fn remove_deletes_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    source.publish(&key, 1, V1);
    let apps = Arc::new(SignedApps::new(dir.path()).unwrap());
    apps.add(&source.link(key.public())).await.unwrap();
    let app_dir = dir.path().join(key.public().to_z32());
    assert!(app_dir.exists());

    assert!(apps.remove(key.public()));
    assert!(!apps.remove(key.public()));
    assert!(!app_dir.exists());
    assert!(apps.connect(key.public()).is_none());
    assert!(matches!(
        apps.check_update(key.public()).await,
        Err(SignedAppError::NotAdded(_))
    ));
}

/// Signs `manifest` over `files` in a directory under `dir` and packs it;
/// returns the manifest and the bundle's path.
fn bundle_of(
    dir: &Path,
    key: &SecretKey,
    manifest: Manifest,
    files: &[(&str, &[u8])],
) -> (SignedManifest, PathBuf) {
    let n = rand_suffix();
    let app = dir.join(format!("app-{n}"));
    for (path, bytes) in files {
        let file = app.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }
    let signed = SignedManifest::sign(key, manifest).unwrap();
    std::fs::write(app.join("kith.manifest"), signed.as_bytes()).unwrap();
    let out = dir.join(format!("b-{n}.kith"));
    bundle::write(&app, &out).unwrap();
    (signed, out)
}

fn rand_suffix() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Writes `files` and their manifest to a directory under `dir` and packs
/// them into `<dir>/v<version>.kith`.
fn make_bundle(dir: &Path, key: &SecretKey, version: u64, files: &[(&str, &[u8])]) -> PathBuf {
    let app = dir.join(format!("app-{version}"));
    let manifest = Manifest {
        version,
        fallback: None,
        files: files
            .iter()
            .map(|(p, b)| (p.to_string(), FileEntry::of(b)))
            .collect(),
        ..Default::default()
    };
    for (path, bytes) in files {
        let file = app.join(path.trim_start_matches('/'));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }
    let signed = SignedManifest::sign(key, manifest).unwrap();
    std::fs::write(app.join("kith.manifest"), signed.as_bytes()).unwrap();
    let out = dir.join(format!("v{version}.kith"));
    assert_eq!(bundle::write(&app, &out).unwrap(), signed);
    out
}

/// A zip with these entries, as is.
fn raw_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

#[tokio::test]
async fn installs_from_a_bundle_without_a_source() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("store");
    let key = SecretKey::generate();
    let id = key.public();
    let v1 = make_bundle(dir.path(), &key, 1, V1);
    let apps = Arc::new(SignedApps::new(&store).unwrap());

    let (host, added) = apps.add_bundle(&v1).await.unwrap();
    assert_eq!(host, host_for(id));
    assert_eq!(added, BundleAdded::Installed { version: 1 });
    let info = apps.info(id).unwrap();
    assert_eq!((info.version, info.source), (1, None));
    // The bundle isn't needed any more.
    std::fs::remove_file(&v1).unwrap();
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v1");
    assert_eq!(get(&apps, id, "/a%20b.txt", SUB).await.text(), "spaced");
    assert_eq!(get(&apps, id, "/docs/", SUB).await.text(), "docs");
    // No source to check (and the page load above didn't try).
    assert!(apps.info(id).unwrap().last_check.is_none());
    let err = apps.check_update(id).await.unwrap_err();
    assert!(matches!(err, SignedAppError::NoSource(_)), "{err}");

    // A restart: its link without a source adds it from the store.
    let local = AppLink::local(id);
    drop(apps);
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    assert_eq!(apps.add(&local).await.unwrap(), host_for(id));
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v1");

    // Removed, only a bundle installs it again.
    assert!(apps.remove(id));
    let err = apps.add(&local).await.unwrap_err();
    assert!(matches!(err, SignedAppError::NoSource(_)), "{err}");
    assert!(apps.hosts().is_empty());
}

#[tokio::test]
async fn bundles_update_apps_from_either_source() {
    let dir = tempfile::tempdir().unwrap();
    let key = SecretKey::generate();
    let id = key.public();
    let apps = Arc::new(SignedApps::new(dir.path().join("store")).unwrap());
    let v1 = make_bundle(dir.path(), &key, 1, V1);
    apps.add_bundle(&v1).await.unwrap();

    // The same version again, or an older one: nothing to do.
    assert_eq!(
        apps.add_bundle(&v1).await.unwrap().1,
        BundleAdded::UpToDate { version: 1 }
    );
    let v2 = make_bundle(dir.path(), &key, 2, &[("/index.html", b"<p>v2")]);
    assert_eq!(
        apps.add_bundle(&v2).await.unwrap().1,
        BundleAdded::Staged { version: 2 }
    );
    assert_eq!(get(&apps, id, "/", SUB).await.text(), "<p>v1");
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v2");
    assert_eq!(
        apps.add_bundle(&v1).await.unwrap().1,
        BundleAdded::UpToDate { version: 2 }
    );

    // An app from a source takes a newer bundle, and keeps its source.
    let source = Source::start().await;
    let other = SecretKey::generate();
    source.publish(&other, 10, V1);
    apps.add(&source.link(other.public())).await.unwrap();
    let v11 = make_bundle(dir.path(), &other, 11, &[("/index.html", b"<p>v11")]);
    assert_eq!(
        apps.add_bundle(&v11).await.unwrap().1,
        BundleAdded::Staged { version: 11 }
    );
    assert_eq!(get(&apps, other.public(), "/", PAGE).await.text(), "<p>v11");
    let info = apps.info(other.public()).unwrap();
    assert_eq!(
        info.source,
        tunnel_core::Source::of(&source.link(other.public()))
    );
    // Its source's older version doesn't go back.
    assert_eq!(
        apps.check_update(other.public()).await.unwrap(),
        UpdateCheck::UpToDate { version: 11 }
    );
    // A source given for the app from a bundle becomes its source.
    source.publish(&key, 3, &[("/index.html", b"<p>v3")]);
    let src = source.link(id).src.unwrap();
    assert_eq!(
        apps.update_from(id, &src).await.unwrap(),
        UpdateCheck::Staged { version: 3 }
    );
    assert_eq!(
        apps.info(id).unwrap().source,
        Some(tunnel_core::Source::Url(src))
    );
}

#[tokio::test]
async fn refuses_bad_bundles() {
    let dir = tempfile::tempdir().unwrap();
    let key = SecretKey::generate();
    let apps = Arc::new(SignedApps::new(dir.path().join("store")).unwrap());
    let path = dir.path().join("bad.kith");
    let bundle_err = |e: &SignedAppError| matches!(e, SignedAppError::Bundle { .. });

    std::fs::write(&path, b"not a zip").unwrap();
    let err = apps.add_bundle(&path).await.unwrap_err();
    assert!(bundle_err(&err), "{err}");

    raw_zip(&path, &[("index.html", b"<p>v1")]);
    let err = apps.add_bundle(&path).await.unwrap_err();
    assert!(bundle_err(&err), "{err}");

    let signed = SignedManifest::sign(
        &key,
        Manifest {
            version: 1,
            fallback: None,
            files: [("/index.html", &b"<p>v1"[..]), ("/app.js", b"ok()")]
                .iter()
                .map(|(p, b)| (p.to_string(), FileEntry::of(b)))
                .collect(),
            ..Default::default()
        },
    )
    .unwrap();
    // A file missing.
    raw_zip(
        &path,
        &[
            ("kith.manifest", signed.as_bytes()),
            ("index.html", b"<p>v1"),
        ],
    );
    let err = apps.add_bundle(&path).await.unwrap_err();
    assert!(bundle_err(&err), "{err}");
    // A file changed.
    raw_zip(
        &path,
        &[
            ("kith.manifest", signed.as_bytes()),
            ("index.html", b"<p>v1"),
            ("app.js", b"evil()"),
        ],
    );
    let err = apps.add_bundle(&path).await.unwrap_err();
    assert!(
        matches!(err, SignedAppError::Hash { ref path } if path == "/app.js"),
        "{err}"
    );
    // A manifest that isn't validly signed.
    let mut forged = signed.as_bytes().to_vec();
    *forged.last_mut().unwrap() ^= 1;
    raw_zip(&path, &[("kith.manifest", &forged)]);
    let err = apps.add_bundle(&path).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Manifest { .. }), "{err}");
    assert!(apps.hosts().is_empty());

    // Entries the manifest doesn't list, and names that would escape a
    // directory, are never extracted: files are stored by hash.
    raw_zip(
        &path,
        &[
            ("kith.manifest", signed.as_bytes()),
            ("index.html", b"<p>v1"),
            ("app.js", b"ok()"),
            ("../escape.txt", b"x"),
        ],
    );
    assert_eq!(
        apps.add_bundle(&path).await.unwrap().1,
        BundleAdded::Installed { version: 1 }
    );
    assert!(!dir.path().join("escape.txt").exists());
}

const V2: &[(&str, &[u8])] = &[("/index.html", b"<p>v2"), ("/same.css", b"p{}")];

#[tokio::test]
async fn release_sources_have_one_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let src = source.url("/rel");
    source.release(dir.path(), "/rel", &key, 1, Some(src.clone()), V1);
    let apps = Arc::new(SignedApps::new(dir.path().join("store")).unwrap());

    apps.add(&source.link_at(id, "/rel")).await.unwrap();
    let hits = source.take_hits();
    assert_eq!(
        hits,
        ["/rel/kith.manifest", "/rel/notes.kith"],
        "one bundle, no files"
    );
    assert_eq!(get(&apps, id, "/a%20b.txt", SUB).await.text(), "spaced");
    // No leftover download.
    let app_dir = dir.path().join("store").join(id.to_z32());
    let names: Vec<_> = std::fs::read_dir(&app_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");

    // A release whose bundle isn't up yet (its manifest is): refused, and
    // tried again later.
    let v2 = source.release(dir.path(), "/rel", &key, 2, Some(src.clone()), V2);
    let stale = source.files.lock().unwrap()["/rel/notes.kith"].clone();
    source.release(dir.path(), "/rel", &key, 1, Some(src.clone()), V1);
    let current = source.files.lock().unwrap()["/rel/notes.kith"].clone();
    {
        let mut files = source.files.lock().unwrap();
        files.insert("/rel/kith.manifest".into(), v2.as_bytes().to_vec());
        files.insert("/rel/notes.kith".into(), current);
    }
    let err = apps.check_update(id).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Incomplete { .. }), "{err}");
    source
        .files
        .lock()
        .unwrap()
        .insert("/rel/notes.kith".into(), stale);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v2");
}

#[tokio::test]
async fn unchanged_manifests_cost_a_304() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    source.publish(&key, 1, V1);
    // Through a redirect, as GitHub's releases/latest/download/ is.
    source
        .redirects
        .lock()
        .unwrap()
        .insert("/latest/kith.manifest".into(), "/app/kith.manifest".into());
    // The files themselves at /latest too (a directory source).
    let mirror = || {
        let mut files = source.files.lock().unwrap();
        let copies: Vec<_> = files
            .iter()
            .filter(|(p, _)| p.starts_with("/app/") && !p.ends_with("/kith.manifest"))
            .map(|(p, b)| (p.replacen("/app/", "/latest/", 1), b.clone()))
            .collect();
        files.extend(copies);
    };
    mirror();
    let link = source.link_at(id, "/latest");
    let store = dir.path().join("store");
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    apps.add(&link).await.unwrap();
    assert_eq!(source.statuses("/app/kith.manifest"), [200]);

    for _ in 0..2 {
        assert_eq!(
            apps.check_update(id).await.unwrap(),
            UpdateCheck::UpToDate { version: 1 }
        );
        assert_eq!(source.statuses("/app/kith.manifest"), [304]);
    }
    // The validators survive a restart.
    drop(apps);
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    apps.add(&link).await.unwrap();
    apps.check_update(id).await.unwrap();
    assert_eq!(source.statuses("/app/kith.manifest"), [304]);

    // A new version is a 200, and the next check a 304 again.
    source.publish(&key, 2, V2);
    mirror();
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
    assert_eq!(source.statuses("/app/kith.manifest"), [200]);
    apps.check_update(id).await.unwrap();
    assert_eq!(source.statuses("/app/kith.manifest"), [304]);

    // A download that fails is tried in full again.
    source.publish(&key, 3, &[("/index.html", b"<p>v3")]);
    apps.check_update(id).await.unwrap_err();
    source.publish(&key, 3, &[("/index.html", b"<p>v3")]);
    mirror();
    source.statuses("/app/kith.manifest");
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 3 }
    );
    assert_eq!(source.statuses("/app/kith.manifest"), [200]);
}

/// `len` bytes that don't compress, the same for the same `seed`.
fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

#[tokio::test]
async fn updates_fetch_only_the_bundles_new_entries() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let src = source.url("/latest");
    // Two large files around a small one, as `releases/latest/download/`
    // serves them: redirected to the newest release's files.
    let (a, z) = (noise(1, 400 << 10), noise(2, 400 << 10));
    let release = |version: u64, page: &[u8], a: &[u8], z: &[u8]| {
        let prefix = format!("/v{version}");
        let files: &[(&str, &[u8])] = &[("/a.mp4", a), ("/index.html", page), ("/z.mp4", z)];
        source.release(dir.path(), &prefix, &key, version, Some(src.clone()), files);
        let mut redirects = source.redirects.lock().unwrap();
        for name in ["kith.manifest", "notes.kith"] {
            redirects.insert(
                format!("/latest/{name}"),
                format!("{}{name}", source.url(&prefix)),
            );
        }
        source.files.lock().unwrap()[&format!("{prefix}/notes.kith")].len()
    };
    let apps = Arc::new(SignedApps::new(dir.path().join("store")).unwrap());

    // A first install gets the whole bundle, without ranges.
    let len = release(1, b"<p>v1", &a, &z);
    apps.add(&source.link_at(id, "/latest")).await.unwrap();
    assert_eq!(source.requests("/v1/notes.kith"), [(200, len)]);

    // An update gets the start of the file (with the manifest), its end
    // (the list of entries) and the new page; only the first request goes
    // through "latest".
    let len = release(2, b"<p>v2", &a, &z);
    source.take_hits();
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
    let got = source.requests("/v2/notes.kith");
    let sent: usize = got.iter().map(|(_, n)| n).sum();
    assert!(got.iter().all(|(s, _)| *s == 206), "{got:?}");
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(sent < len / 4, "{sent} of {len} bytes");
    let hits = source.take_hits();
    assert_eq!(
        hits.iter().filter(|h| *h == "/latest/notes.kith").count(),
        1,
        "{hits:?}"
    );
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v2");
    assert_eq!(get(&apps, id, "/z.mp4", SUB).await.body, z);

    // A host without ranges sends all of it, once.
    source.ranges.store(false, Ordering::Relaxed);
    let len = release(3, b"<p>v3", &a, &z);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 3 }
    );
    assert_eq!(source.requests("/v3/notes.kith"), [(200, len)]);
    source.ranges.store(true, Ordering::Relaxed);

    // When most of it changed, the whole file after its start and end.
    let (a2, z2) = (noise(3, 400 << 10), noise(4, 400 << 10));
    let len = release(4, b"<p>v3", &a2, &z2);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 4 }
    );
    let got = source.requests("/v4/notes.kith");
    assert_eq!(
        got.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        [206, 206, 200]
    );
    assert_eq!(got[2].1, len);
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v3");
    assert_eq!(get(&apps, id, "/a.mp4", SUB).await.body, a2);
}

#[tokio::test]
async fn declared_sources_take_over_once_they_work() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let (old, new) = (source.url("/old"), source.url("/new"));
    source.release(dir.path(), "/old", &key, 1, Some(old.clone()), V1);
    let store = dir.path().join("store");
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    apps.add(&source.link_at(id, "/old")).await.unwrap();

    // Version 2 moves to /new, which isn't up yet: it comes from /old, and
    // /old stays the source.
    source.release(dir.path(), "/old", &key, 2, Some(new.clone()), V2);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), old);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::UpToDate { version: 2 }
    );
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), old);

    // /new comes up, at the same version: it takes over.
    source.release(dir.path(), "/new", &key, 2, Some(new.clone()), V2);
    apps.check_update(id).await.unwrap();
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), new);
    // ...also after a restart, and /old isn't asked any more.
    drop(apps);
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    apps.add(&source.link_at(id, "/old")).await.unwrap();
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), new);
    source.take_hits();
    source.release(dir.path(), "/new", &key, 3, Some(new.clone()), V1);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 3 }
    );
    let hits = source.take_hits();
    assert!(hits.iter().all(|h| h.starts_with("/new/")), "{hits:?}");

    // A release that names a source with a typo strands no one.
    let typo = source.url("/nwe");
    source.release(dir.path(), "/new", &key, 4, Some(typo.clone()), V2);
    apps.check_update(id).await.unwrap();
    source.release(dir.path(), "/new", &key, 5, Some(typo), V1);
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 5 }
    );
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), new);
}

#[tokio::test]
async fn a_link_or_a_file_rescues_a_stranded_app() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let old = source.url("/old");
    source.release(dir.path(), "/old", &key, 1, Some(old), V1);
    let apps = Arc::new(SignedApps::new(dir.path().join("store")).unwrap());
    apps.add(&source.link_at(id, "/old")).await.unwrap();

    // /old is gone; the publisher moved to /new without a release that
    // says so. A link to /new makes it the source.
    source.files.lock().unwrap().clear();
    let new = source.url("/new");
    source.release(dir.path(), "/new", &key, 2, Some(new.clone()), V2);
    assert!(apps.check_update(id).await.is_err());
    // Adding the app again changes nothing; a source given is checked
    // first: one without the app (here, another app's) is refused.
    apps.add(&source.link_at(id, "/new")).await.unwrap();
    assert!(apps.check_update(id).await.is_err());
    let other_app = SecretKey::generate();
    source.release(dir.path(), "/elsewhere", &other_app, 9, None, V1);
    let elsewhere = source.link_at(id, "/elsewhere").src.unwrap();
    let err = apps.update_from(id, &elsewhere).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Manifest { .. }), "{err}");
    assert_eq!(
        apps.info(id).unwrap().source.unwrap().to_string(),
        source.url("/old")
    );
    // A mirror of an older release, signed by the app's key, is refused
    // too: it would hold the app back.
    source.release(dir.path(), "/stale", &key, 0, None, V1);
    let stale = source.link_at(id, "/stale").src.unwrap();
    let err = apps.update_from(id, &stale).await.unwrap_err();
    assert!(
        matches!(
            err,
            SignedAppError::Older {
                version: 0,
                have: 1,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(
        apps.info(id).unwrap().source.unwrap().to_string(),
        source.url("/old")
    );
    let given = source.link_at(id, "/new").src.unwrap();
    assert_eq!(
        apps.update_from(id, &given).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
    assert_eq!(apps.info(id).unwrap().source.unwrap().to_string(), new);

    // An app from a file whose manifest declares a source updates from it.
    let other = SecretKey::generate();
    let at = source.url("/other");
    let manifest = Manifest {
        version: 1,
        source: Some(at.clone()),
        files: [("/index.html".to_owned(), FileEntry::of(b"<p>v1"))].into(),
        ..Default::default()
    };
    let (_, file) = bundle_of(dir.path(), &other, manifest, &[("/index.html", b"<p>v1")]);
    apps.add_bundle(&file).await.unwrap();
    assert_eq!(
        apps.info(other.public())
            .unwrap()
            .source
            .unwrap()
            .to_string(),
        at
    );
    source.release(dir.path(), "/other", &other, 2, Some(at), V2);
    assert_eq!(
        apps.check_update(other.public()).await.unwrap(),
        UpdateCheck::Staged { version: 2 }
    );
}

#[tokio::test]
async fn checks_are_recorded_and_announced() {
    let dir = tempfile::tempdir().unwrap();
    let source = Source::start().await;
    let key = SecretKey::generate();
    let id = key.public();
    let src = source.url("/rel");
    source.release(dir.path(), "/rel", &key, 1, Some(src.clone()), V1);
    let store = dir.path().join("store");
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    let mut changes = apps.subscribe();
    apps.add(&source.link_at(id, "/rel")).await.unwrap();
    assert_eq!(changes.try_recv().unwrap(), id);
    let installed = apps.info(id).unwrap();
    assert!(installed.last_check.is_none() && installed.last_ok_ms.is_some());

    // Up to date.
    apps.check_update(id).await.unwrap();
    assert_eq!(changes.try_recv().unwrap(), id);
    let check = apps.info(id).unwrap().last_check.unwrap();
    assert_eq!(check.outcome, CheckOutcome::UpToDate { version: 1 });
    assert_eq!(check.warning, None);

    // A release whose bundle lags its manifest: incomplete, kept as the
    // last check, while the last success stays.
    let ok = apps.info(id).unwrap().last_ok_ms;
    let v1_bundle = source.files.lock().unwrap()["/rel/notes.kith"].clone();
    source.release(dir.path(), "/rel", &key, 2, Some(src.clone()), V2);
    source
        .files
        .lock()
        .unwrap()
        .insert("/rel/notes.kith".into(), v1_bundle);
    let err = apps.check_update(id).await.unwrap_err();
    assert!(matches!(err, SignedAppError::Incomplete { .. }), "{err}");
    let info = apps.info(id).unwrap();
    assert!(matches!(
        info.last_check.unwrap().outcome,
        CheckOutcome::Failed {
            kind: FailureKind::Incomplete,
            ..
        }
    ));
    assert_eq!(info.last_ok_ms, ok);

    // A release naming a source with a typo: once it is the newest, the
    // next check works from the old source, with a warning. A staged
    // version is announced when it applies too.
    let typo = source.url("/rle");
    source.release(dir.path(), "/rel", &key, 3, Some(typo.clone()), V2);
    apps.check_update(id).await.unwrap();
    let check = apps.info(id).unwrap().last_check.unwrap();
    assert_eq!(check.outcome, CheckOutcome::Staged { version: 3 });
    assert_eq!(check.warning, None);
    apps.check_update(id).await.unwrap();
    let check = apps.info(id).unwrap().last_check.unwrap();
    assert_eq!(check.outcome, CheckOutcome::UpToDate { version: 3 });
    assert!(
        check.warning.unwrap().starts_with(&typo),
        "names the source"
    );
    while changes.try_recv().is_ok() {}
    get(&apps, id, "/", PAGE).await;
    assert_eq!(changes.try_recv().unwrap(), id);

    // All of it survives a restart.
    drop(apps);
    let apps = Arc::new(SignedApps::new(&store).unwrap());
    apps.add(&source.link_at(id, "/rel")).await.unwrap();
    let check = apps.info(id).unwrap().last_check.unwrap();
    assert_eq!(check.outcome, CheckOutcome::UpToDate { version: 3 });
    assert!(check.warning.is_some());

    // Unreachable.
    source.files.lock().unwrap().clear();
    apps.check_update(id).await.unwrap_err();
    assert!(matches!(
        apps.info(id).unwrap().last_check.unwrap().outcome,
        CheckOutcome::Failed {
            kind: FailureKind::Unreachable,
            ..
        }
    ));
}
