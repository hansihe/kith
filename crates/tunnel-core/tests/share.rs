//! An app shared from a computer (`kith share`): `kith-server`'s
//! `ShareServer`, the client ([`ShareClient`]), and signed apps installed
//! and updated from it, over loopback iroh.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::header;
use hyper::{Request, StatusCode};
use hyper_util::rt::TokioIo;
use iroh::address_lookup::MemoryLookup;
use iroh::protocol::Router;
use iroh::{Endpoint, PublicKey, SecretKey};
use kith_server::{ShareEvent, ShareServer};
use tokio::sync::broadcast;
use tunnel_core::kith_proto::{
    AppLink, FileEntry, InstallSecret, Manifest, SHARE_ALPN, SignedManifest,
};
use tunnel_core::{
    CheckOutcome, FailureKind, ShareClient, SignedAppError, SignedApps, Source, UpdateCheck,
};

use common::{local_builder, local_endpoint};

struct Shared {
    key: SecretKey,
    secret: InstallSecret,
    share: ShareServer,
    endpoint: Endpoint,
    _router: Router,
    _dir: tempfile::TempDir,
}

/// Shares `files` (path, contents) as version 7, from a directory of
/// their own.
async fn share(files: &[(&str, &[u8])]) -> (Shared, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let mut listed = BTreeMap::new();
    for (path, bytes) in files {
        let file = dir.path().join(path.trim_start_matches('/'));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, bytes).unwrap();
        listed.insert(path.to_string(), FileEntry::of(bytes));
    }
    let key = SecretKey::generate();
    let manifest = SignedManifest::sign(
        &key,
        Manifest {
            version: 7,
            files: listed,
            ..Default::default()
        },
    )
    .unwrap();
    let secret = InstallSecret::generate();
    let share = ShareServer::new(manifest, dir.path(), secret);
    let endpoint = local_builder()
        .secret_key(key.clone())
        .alpns(vec![SHARE_ALPN.to_vec()])
        .bind()
        .await
        .unwrap();
    let router = share.register(Router::builder(endpoint.clone())).spawn();
    let root = dir.path().to_owned();
    (
        Shared {
            key,
            secret,
            share,
            endpoint,
            _router: router,
            _dir: dir,
        },
        root,
    )
}

async fn client(shared: &Shared, secret: InstallSecret) -> ShareClient {
    let endpoint = local_endpoint(vec![]).await;
    ShareClient::connect(&endpoint, shared.endpoint.addr(), secret)
        .await
        .unwrap()
}

async fn body(response: hyper::Response<hyper::body::Incoming>) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

#[test]
fn serves_the_manifest_and_files_to_the_secret() {
    common::run(async {
        let (shared, _) = share(&[("/index.html", b"<p>hi"), ("/a b/c.js", b"1")]).await;
        let mut events = shared.share.events();
        let client = client(&shared, shared.secret).await;

        let manifest = client.manifest().await.unwrap();
        assert_eq!(manifest.publisher(), shared.key.public());
        assert_eq!(manifest.version(), 7);

        let response = client.get("/a b/c.js", &[]).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body(response).await, b"1");
        let response = client.get("/index.html", &[]).await.unwrap();
        assert_eq!(body(response).await, b"<p>hi");
        let response = client.get("/nope", &[]).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // A conditional request for an unchanged manifest.
        let response = client.get("/kith.manifest", &[]).await.unwrap();
        let etag = response.headers()[header::ETAG]
            .to_str()
            .unwrap()
            .to_owned();
        let response = client
            .get("/kith.manifest", &[(header::IF_NONE_MATCH, etag)])
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        client.done(7).await.unwrap();
        assert_eq!(
            events.recv().await.unwrap(),
            ShareEvent::Done { version: 7 }
        );
    });
}

#[test]
fn refuses_another_secret() {
    common::run(async {
        let (shared, _) = share(&[("/index.html", b"<p>hi")]).await;
        let mut events = shared.share.events();
        let client = client(&shared, InstallSecret::generate()).await;
        let err = client.manifest().await.unwrap_err();
        assert!(matches!(err, SignedAppError::SecretRefused { .. }), "{err}");
        assert!(matches!(
            client.get("/index.html", &[]).await,
            Err(SignedAppError::SecretRefused { .. })
        ));
        assert!(matches!(
            client.done(7).await,
            Err(SignedAppError::SecretRefused { .. })
        ));
        assert_eq!(events.recv().await.unwrap(), ShareEvent::Refused);
    });
}

#[test]
fn refuses_a_file_changed_since_signing() {
    common::run(async {
        let (shared, root) = share(&[("/index.html", b"<p>hi")]).await;
        fs::write(root.join("index.html"), b"<p>changed").unwrap();
        let client = client(&shared, shared.secret).await;
        let response = client.get("/index.html", &[]).await.unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        fs::remove_file(Path::new(&root).join("index.html")).unwrap();
        let response = client.get("/index.html", &[]).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    });
}

/// A computer running `kith share` for one app, which the phone's
/// endpoints find by the app's id (as address lookup does).
struct Computer {
    key: SecretKey,
    secret: InstallSecret,
    lookup: MemoryLookup,
    dir: tempfile::TempDir,
    running: Option<(ShareServer, Router)>,
}

impl Computer {
    fn new() -> Self {
        Self {
            key: SecretKey::generate(),
            secret: InstallSecret::generate(),
            lookup: MemoryLookup::new(),
            dir: tempfile::tempdir().unwrap(),
            running: None,
        }
    }

    fn id(&self) -> PublicKey {
        self.key.public()
    }

    fn link(&self) -> AppLink {
        AppLink::shared(self.id(), self.secret)
    }

    /// Writes `files`, signs them as `version` and shares them, as running
    /// `kith share` again does (stopping the last run).
    async fn share(
        &mut self,
        version: u64,
        files: &[(&str, &[u8])],
    ) -> broadcast::Receiver<ShareEvent> {
        self.stop().await;
        let mut listed = BTreeMap::new();
        for (path, bytes) in files {
            let file = self.dir.path().join(path.trim_start_matches('/'));
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, bytes).unwrap();
            listed.insert(path.to_string(), FileEntry::of(bytes));
        }
        let manifest = SignedManifest::sign(
            &self.key,
            Manifest {
                version,
                files: listed,
                ..Default::default()
            },
        )
        .unwrap();
        let share = ShareServer::new(manifest, self.dir.path(), self.secret);
        let events = share.events();
        let endpoint = local_builder()
            .secret_key(self.key.clone())
            .alpns(vec![SHARE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        self.lookup.add_endpoint_info(endpoint.addr());
        let router = share.register(Router::builder(endpoint)).spawn();
        self.running = Some((share, router));
        events
    }

    async fn stop(&mut self) {
        if let Some((_, router)) = self.running.take() {
            router.shutdown().await.unwrap();
        }
    }

    /// A phone's signed apps, in `dir`, that dial this computer.
    fn phone(&self, dir: &Path) -> Arc<SignedApps> {
        let lookup = self.lookup.clone();
        Arc::new(
            SignedApps::new(dir)
                .unwrap()
                .dial_with(move || local_builder().address_lookup(lookup.clone())),
        )
    }
}

/// The next `Done` the computer hears of.
async fn done(events: &mut broadcast::Receiver<ShareEvent>) -> u64 {
    loop {
        if let ShareEvent::Done { version } = events.recv().await.unwrap() {
            return version;
        }
    }
}

/// Waits until `id`'s last check is `outcome`.
async fn checked(apps: &SignedApps, id: PublicKey, outcome: CheckOutcome) {
    let mut changes = apps.subscribe();
    while apps.info(id).and_then(|i| i.last_check).map(|c| c.outcome) != Some(outcome.clone()) {
        changes.recv().await.unwrap();
    }
}

/// A top-level page load of `path`, as Gecko marks it: the body.
async fn page_load(apps: &Arc<SignedApps>, id: PublicKey, path: &str) -> Vec<u8> {
    let stream = apps.connect(id).expect("added");
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(conn);
    let req = Request::get(path)
        .header(header::HOST, tunnel_core::host_for(id))
        .header("sec-fetch-mode", "navigate")
        .header("sec-fetch-dest", "document")
        .body(Empty::<Bytes>::new())
        .unwrap();
    let res = sender.send_request(req).await.unwrap();
    body(res).await
}

#[test]
fn installs_and_updates_from_the_computer() {
    common::run(async {
        let mut computer = Computer::new();
        let id = computer.id();
        let mut events = computer
            .share(1, &[("/index.html", b"<p>v1"), ("/same.js", b"1")])
            .await;
        let dir = tempfile::tempdir().unwrap();
        let apps = computer.phone(dir.path());

        apps.add(&computer.link()).await.unwrap();
        assert_eq!(done(&mut events).await, 1);
        let info = apps.info(id).unwrap();
        assert_eq!(info.version, 1);
        assert_eq!(info.source, Some(Source::Shared(computer.secret)));
        assert_eq!(page_load(&apps, id, "/").await, b"<p>v1");
        checked(&apps, id, CheckOutcome::UpToDate { version: 1 }).await;

        // Every page load checks, not hourly: the computer is mostly off.
        let mut events = computer
            .share(2, &[("/index.html", b"<p>v2"), ("/same.js", b"1")])
            .await;
        assert_eq!(page_load(&apps, id, "/").await, b"<p>v1");
        assert_eq!(done(&mut events).await, 2);
        checked(&apps, id, CheckOutcome::Staged { version: 2 }).await;
        let mut events = computer.share(3, &[("/index.html", b"<p>v3")]).await;
        assert_eq!(page_load(&apps, id, "/").await, b"<p>v2");
        assert_eq!(done(&mut events).await, 3);
        checked(&apps, id, CheckOutcome::Staged { version: 3 }).await;

        // An unchanged manifest is a 304, and up to date.
        assert_eq!(
            apps.check_update(id).await.unwrap(),
            UpdateCheck::UpToDate { version: 3 }
        );
        assert_eq!(page_load(&apps, id, "/").await, b"<p>v3");

        // Scanning the code again says so on the computer.
        assert_eq!(
            apps.update_from(id, Source::Shared(computer.secret))
                .await
                .unwrap(),
            UpdateCheck::UpToDate { version: 3 }
        );
        assert_eq!(done(&mut events).await, 3);
    });
}

#[test]
fn remembers_the_secret_across_restarts() {
    common::run(async {
        let mut computer = Computer::new();
        let id = computer.id();
        let mut events = computer.share(1, &[("/index.html", b"<p>v1")]).await;
        let dir = tempfile::tempdir().unwrap();
        computer
            .phone(dir.path())
            .add(&computer.link())
            .await
            .unwrap();
        done(&mut events).await;
        let raw = fs::read_to_string(dir.path().join(id.to_z32()).join("source.json")).unwrap();
        assert!(raw.contains(&computer.secret.to_string()), "{raw}");

        // A restart adds it by its key alone, as the app list does.
        let apps = computer.phone(dir.path());
        apps.add(&AppLink::local(id)).await.unwrap();
        assert_eq!(
            apps.info(id).unwrap().source,
            Some(Source::Shared(computer.secret))
        );
        computer.share(2, &[("/index.html", b"<p>v2")]).await;
        assert_eq!(
            apps.check_update(id).await.unwrap(),
            UpdateCheck::Staged { version: 2 }
        );
    });
}

#[test]
fn a_new_install_secret_needs_the_new_code() {
    common::run(async {
        let mut computer = Computer::new();
        let id = computer.id();
        let mut events = computer.share(1, &[("/index.html", b"<p>v1")]).await;
        let dir = tempfile::tempdir().unwrap();
        let apps = computer.phone(dir.path());
        apps.add(&computer.link()).await.unwrap();
        done(&mut events).await;

        // `kith share --new-install-secret`.
        let old = computer.secret;
        computer.secret = InstallSecret::generate();
        computer.share(2, &[("/index.html", b"<p>v2")]).await;
        let err = apps.check_update(id).await.unwrap_err();
        assert!(matches!(err, SignedAppError::SecretRefused { .. }), "{err}");
        let check = apps.info(id).unwrap().last_check.unwrap();
        assert!(
            matches!(
                check.outcome,
                CheckOutcome::Failed {
                    kind: FailureKind::SecretRefused,
                    ..
                }
            ),
            "{check:?}"
        );

        // A new device with the old code gets nothing.
        let elsewhere = tempfile::tempdir().unwrap();
        let err = computer
            .phone(elsewhere.path())
            .add(&AppLink::shared(id, old))
            .await
            .unwrap_err();
        assert!(matches!(err, SignedAppError::SecretRefused { .. }), "{err}");

        // The new code updates the app, and becomes its source.
        assert_eq!(
            apps.update_from(id, Source::Shared(computer.secret))
                .await
                .unwrap(),
            UpdateCheck::Staged { version: 2 }
        );
        assert_eq!(
            apps.info(id).unwrap().source,
            Some(Source::Shared(computer.secret))
        );
    });
}
