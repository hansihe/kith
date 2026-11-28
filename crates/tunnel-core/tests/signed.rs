//! Signed apps end to end, from a local HTTP source or a `.kith` bundle:
//! installing, serving, updating, and what is refused.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tunnel_core::iroh::{PublicKey, SecretKey};
use tunnel_core::kith_proto::{AppLink, FileEntry, Manifest, SignedManifest};
use tunnel_core::{BundleAdded, SignedAppError, SignedApps, UpdateCheck, bundle, host_for};

/// A static host: paths to bytes, changed by the test.
struct Source {
    port: u16,
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    hits: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Source {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let files: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        let hits: Arc<Mutex<Vec<String>>> = Arc::default();
        let (f, h) = (files.clone(), hits.clone());
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (f, h) = (f.clone(), h.clone());
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |req: Request<_>| {
                        let path = percent_encoding::percent_decode_str(req.uri().path())
                            .decode_utf8()
                            .unwrap()
                            .into_owned();
                        h.lock().unwrap().push(path.clone());
                        let body = f.lock().unwrap().get(&path).cloned();
                        async move {
                            Ok::<_, Infallible>(match body {
                                Some(b) => Response::new(Full::new(Bytes::from(b))),
                                None => {
                                    let mut r = Response::new(Full::new(Bytes::new()));
                                    *r.status_mut() = StatusCode::NOT_FOUND;
                                    r
                                }
                            })
                        }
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
            hits,
            task,
        }
    }

    fn link(&self, key: PublicKey) -> AppLink {
        AppLink::new(key, &format!("http://127.0.0.1:{}/app", self.port)).unwrap()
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
    assert!(info.checked.is_some());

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
    assert_eq!((info.version, info.src), (1, None));
    // The bundle isn't needed any more.
    std::fs::remove_file(&v1).unwrap();
    assert_eq!(get(&apps, id, "/", PAGE).await.text(), "<p>v1");
    assert_eq!(get(&apps, id, "/a%20b.txt", SUB).await.text(), "spaced");
    assert_eq!(get(&apps, id, "/docs/", SUB).await.text(), "docs");
    // No source to check (and the page load above didn't try).
    assert!(apps.info(id).unwrap().checked.is_none());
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
    assert_eq!(info.src, source.link(other.public()).src);
    // Its source's older version doesn't go back.
    assert_eq!(
        apps.check_update(other.public()).await.unwrap(),
        UpdateCheck::UpToDate { version: 11 }
    );
    // A source link for the app from a bundle gives it a source.
    source.publish(&key, 3, &[("/index.html", b"<p>v3")]);
    apps.add(&source.link(id)).await.unwrap();
    assert_eq!(
        apps.check_update(id).await.unwrap(),
        UpdateCheck::Staged { version: 3 }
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
