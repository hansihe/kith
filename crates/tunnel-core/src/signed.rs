//! Signed apps: apps whose pages come from files a publisher signed (see
//! [`SignedManifest`]), not from an iroh server.
//!
//! [`SignedApps`] fetches the files a `kith.manifest` lists from the app's
//! source (a [`Source`]: an [`AppLink`]'s `src`, or the computer sharing
//! the app, its `share`), or takes them from a `.kith` bundle
//! ([`Bundle`]), checks each against its hash, keeps them on disk and
//! serves them itself at the app's origin, `<publisher key>.alt`, with a
//! small HTTP server on each SOCKS connection. Nothing is proxied to the
//! source: the page never talks to it, so it needs no header rewriting,
//! and the app works offline.
//!
//! Updates: on a top-level page load ([`is_page_load`]) an update that is
//! ready is switched to, and at most every [`UPDATE_INTERVAL`] the
//! manifest is fetched again in the background (for apps with a source;
//! for one shared from a computer, on every page load, as the computer is
//! mostly off).
//! A validly signed manifest with a higher version, from the source or
//! from a bundle opened later, has its new files fetched or extracted, and
//! is applied at the next page load once all of them are verified. Old
//! files are deleted when a version is applied.
//!
//! Sources: an app remembers one (its add link's `src`, or the last one a
//! newer version came from), and its newest manifest may declare another
//! ([`Manifest::source`](kith_proto::Manifest::source)). A check asks both
//! and takes the newest validly signed answer, so a declared source takes
//! over once it works, and a broken one strands no one. Manifests are
//! fetched with the validators (`ETag`, `Last-Modified`) of the last one
//! processed from that URL, so an unchanged one costs a `304`. A source
//! whose manifest names a [`bundle`](kith_proto::Manifest::bundle) has
//! the files as that one `.kith` file (GitHub Releases), not one by one.
//!
//! Shared apps: the computer running `kith share` is reached over iroh, at
//! the app's id, with the install secret (see [`ShareClient`]), on an
//! endpoint made for the check and closed after it: devices have no
//! identity there. After installing or staging a version from it, the
//! phone tells it so (`POST /done`).
//!
//! [`AppRouter`] puts this in front of an [`IrohConnector`]: `<id>.alt` of
//! a signed app is served here, everything else (backends,
//! `<backend>.<app>.alt`, included) goes over iroh.
//!
//! On disk, under the directory given to [`SignedApps::new`]:
//!
//! ```text
//! <app z-base-32>/current.manifest   the version served
//! <app z-base-32>/staged.manifest    the next one, all its files present
//! <app z-base-32>/files/<sha256>     every file of both, by hash
//! <app z-base-32>/source.json        the remembered source (with a
//!                                    shared app's install secret),
//!                                    validators, the last check
//! ```

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use iroh::endpoint::{Builder, presets};
use iroh::{Endpoint, PublicKey};
use kith_proto::{
    AppLink, FileEntry, InstallSecret, MANIFEST_FILE, MAX_MANIFEST_LEN, ManifestError,
    SignedManifest,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};
use url::Url;

use crate::bundle::{self, Bundle};
use crate::connector::{BoxStream, ConnectError, Connector};
use crate::ranged;
use crate::share::ShareClient;
use crate::{IrohConnector, host_for, id_from_host};

/// How often a page load checks for an update, at most. An app shared
/// from a computer is checked on every page load instead (one check at a
/// time).
pub const UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Largest file a manifest may list.
pub const MAX_FILE_LEN: u64 = 256 << 20;

/// Largest bundle fetched from a source.
pub const MAX_BUNDLE_LEN: u64 = 1 << 30;

/// Files fetched at the same time.
const PARALLEL_FETCHES: usize = 6;

const CURRENT: &str = "current.manifest";
const STAGED: &str = "staged.manifest";
const FILES: &str = "files";
const SOURCE: &str = "source.json";

/// The key of a shared app's validators in `source.json`.
const SHARED_KEY: &str = "kith-share:/kith.manifest";

/// Where a signed app's files come from.
#[derive(Clone, PartialEq, Eq)]
pub enum Source {
    /// A directory, or a bundle, over https: a base URL (an add link's
    /// `src`).
    Url(Url),
    /// The computer sharing the app (`kith share`), over iroh: the
    /// endpoint with the app's key, which wants this install secret (an
    /// add link's `share`).
    Shared(InstallSecret),
}

impl Source {
    /// An add link's source, if it has one.
    pub fn of(link: &AppLink) -> Option<Self> {
        match (&link.src, link.share) {
            (_, Some(secret)) => Some(Self::Shared(secret)),
            (Some(src), None) => Some(Self::Url(src.clone())),
            (None, None) => None,
        }
    }

    /// The add link of app `id` with this source.
    pub fn link(&self, id: PublicKey) -> AppLink {
        match self {
            Self::Url(src) => AppLink {
                publisher: id,
                src: Some(src.clone()),
                share: None,
            },
            Self::Shared(secret) => AppLink::shared(id, *secret),
        }
    }

    /// The base URL of an https source.
    pub fn url(&self) -> Option<&Url> {
        match self {
            Self::Url(src) => Some(src),
            Self::Shared(_) => None,
        }
    }

    pub fn is_shared(&self) -> bool {
        matches!(self, Self::Shared(_))
    }

    /// Where its validators are kept in `source.json`.
    fn key(&self) -> String {
        match self {
            Self::Url(src) => manifest_url(src).to_string(),
            Self::Shared(_) => SHARED_KEY.to_owned(),
        }
    }
}

impl From<Url> for Source {
    fn from(src: Url) -> Self {
        Self::Url(src)
    }
}

impl From<&Url> for Source {
    fn from(src: &Url) -> Self {
        Self::Url(src.clone())
    }
}

/// The URL, or for a shared app, words: the secret isn't for logs.
impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(src) => src.fmt(f),
            Self::Shared(_) => f.write_str("the computer sharing it"),
        }
    }
}

impl fmt::Debug for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url(src) => f.debug_tuple("Url").field(&src.as_str()).finish(),
            Self::Shared(secret) => f.debug_tuple("Shared").field(secret).finish(),
        }
    }
}

/// Why installing or updating a signed app failed.
#[derive(Debug, thiserror::Error)]
pub enum SignedAppError {
    /// No answer, or not a 200 (offline, the source is down, a file isn't
    /// uploaded yet). Trying again later may work.
    #[error("fetching {url}: {error}")]
    Fetch { url: String, error: String },
    /// The `kith.manifest` (at a source's URL, or in a bundle) isn't
    /// validly signed by the app's key.
    #[error("{from}: {error}")]
    Manifest {
        from: String,
        #[source]
        error: ManifestError,
    },
    /// The bundle file isn't a zip archive, or lacks the manifest or a
    /// file it lists.
    #[error("{path}: {error}")]
    Bundle { path: String, error: String },
    /// A file's bytes don't match its hash in the manifest (a partial
    /// upload, a stale cache, or tampering).
    #[error("{path}: not the file the manifest lists")]
    Hash { path: String },
    #[error("{path}: larger than {MAX_FILE_LEN} bytes")]
    TooLarge { path: String },
    #[error("{0} isn't added")]
    NotAdded(String),
    /// A source's bundle doesn't hold the manifest the source serves next
    /// to it: a release still uploading. Trying again later may work.
    #[error("{url}: not the bundle of the source's {MANIFEST_FILE} (still uploading?)")]
    Incomplete { url: String },
    /// The app has no source (it was installed from a bundle), so its
    /// files can't be fetched, nor updates checked for.
    #[error("{0} has no source: it is installed from a bundle file")]
    NoSource(String),
    /// A source given for an app ([`SignedApps::update_from`]) has an
    /// older version than the phone: switching to it would hold the app
    /// back, so the source the app has stays.
    #[error("{from} has version {version}, older than this phone's {have}")]
    Older {
        from: String,
        version: u64,
        have: u64,
    },
    /// The computer sharing the app refused the install secret: it was
    /// changed (`kith share --new-install-secret`), so this device needs
    /// the new code.
    #[error("{from} refused the install secret: it changed, scan the new code")]
    SecretRefused { from: String },
    #[error("storage: {0}")]
    Io(#[from] io::Error),
}

/// What [`SignedApps::check_update`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheck {
    /// Nothing newer than `version` (the installed or the staged one).
    UpToDate { version: u64 },
    /// `version` is fetched and verified, and applies at the next page load.
    Staged { version: u64 },
}

/// What [`SignedApps::add_bundle`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleAdded {
    /// The app wasn't on the phone; `version` is installed.
    Installed { version: u64 },
    /// The phone had an older version: `version` applies at the next page
    /// load.
    Staged { version: u64 },
    /// The phone has `version` already, the bundle's or a newer one.
    UpToDate { version: u64 },
}

/// What [`SignedApps::info`] says about an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInfo {
    pub version: u64,
    /// A newer version waiting for the next page load.
    pub staged: Option<u64>,
    /// Where updates come from: the remembered source, else the one the
    /// manifest declares. `None` for an app from a bundle without one.
    pub source: Option<Source>,
    /// The last update check's result (kept across restarts).
    pub last_check: Option<LastCheck>,
    /// When a check last worked, or the app was installed (ms since the
    /// Unix epoch).
    pub last_ok_ms: Option<u64>,
}

/// An update check's result, see [`AppInfo::last_check`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastCheck {
    /// When it finished, in ms since the Unix epoch.
    pub at_ms: u64,
    pub outcome: CheckOutcome,
    /// A source that failed while another answered, e.g. one a release
    /// names with a typo: `"<source>: <error>"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum CheckOutcome {
    UpToDate { version: u64 },
    Staged { version: u64 },
    Failed { kind: FailureKind, detail: String },
}

/// Why a check failed, for what to tell the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    /// No answer, or not a 200: offline, the host is down.
    Unreachable,
    /// A release still uploading ([`SignedAppError::Incomplete`]).
    Incomplete,
    /// Something that isn't the app: a bad signature, a file that doesn't
    /// match, a broken bundle.
    Invalid,
    NoSource,
    /// The computer sharing the app refused its install secret
    /// ([`SignedAppError::SecretRefused`]): the device needs the new code.
    SecretRefused,
    Other,
}

impl SignedAppError {
    pub fn kind(&self) -> FailureKind {
        match self {
            Self::Fetch { .. } => FailureKind::Unreachable,
            Self::Incomplete { .. } => FailureKind::Incomplete,
            Self::Manifest { .. }
            | Self::Bundle { .. }
            | Self::Hash { .. }
            | Self::TooLarge { .. } => FailureKind::Invalid,
            Self::NoSource(_) => FailureKind::NoSource,
            Self::SecretRefused { .. } => FailureKind::SecretRefused,
            Self::NotAdded(_) | Self::Older { .. } | Self::Io(_) => FailureKind::Other,
        }
    }
}

/// The signed apps this phone has, see the [module docs](self).
pub struct SignedApps {
    dir: PathBuf,
    http: reqwest::Client,
    /// Makes the endpoints that dial a computer sharing an app.
    dial: Box<dyn Fn() -> Builder + Send + Sync>,
    apps: Mutex<HashMap<PublicKey, Arc<App>>>,
    /// One [`add`](Self::add) at a time.
    adding: tokio::sync::Mutex<()>,
    /// Apps whose [`info`](Self::info) changed.
    changes: broadcast::Sender<PublicKey>,
}

struct App {
    id: PublicKey,
    dir: PathBuf,
    changes: broadcast::Sender<PublicKey>,
    state: Mutex<AppState>,
    /// Held while fetching or deleting files, so deleting old files never
    /// races fetching new ones.
    files: tokio::sync::Mutex<()>,
}

struct AppState {
    /// The source this phone knows: the add link's, or the last one a
    /// newer version came from. Kept in `source.json`.
    src: Option<Source>,
    /// Per manifest URL, the validators of the last manifest processed
    /// from it. Kept in `source.json`.
    validators: HashMap<String, Validators>,
    current: Arc<SignedManifest>,
    staged: Option<Arc<SignedManifest>>,
    /// When the last update check started (for [`UPDATE_INTERVAL`]).
    check_started: Option<Instant>,
    /// An update check is running.
    checking: bool,
    /// Kept in `source.json`.
    last_check: Option<LastCheck>,
    last_ok_ms: Option<u64>,
}

/// What a conditional request for a manifest sends back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Validators {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
    /// The manifest's version, which a `304` stands for.
    version: u64,
}

/// `source.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SourceFile {
    #[serde(default)]
    src: Option<Url>,
    /// A shared app's install secret: its source is the computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share: Option<InstallSecret>,
    #[serde(default)]
    validators: HashMap<String, Validators>,
    #[serde(default)]
    last_check: Option<LastCheck>,
    #[serde(default)]
    last_ok_ms: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl SignedApps {
    /// Keeps apps' files under `dir` (created if missing).
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            http: http_client(),
            dial: Box::new(|| Endpoint::builder(presets::N0)),
            apps: Mutex::default(),
            adding: tokio::sync::Mutex::new(()),
            changes: broadcast::channel(64).0,
        })
    }

    /// Where the endpoints that dial a computer sharing an app come from
    /// (each is bound with a fresh key). Default: n0's relays and address
    /// lookup, which find the computer by the app's id.
    pub fn dial_with(mut self, make_builder: impl Fn() -> Builder + Send + Sync + 'static) -> Self {
        self.dial = Box::new(make_builder);
        self
    }

    /// Hears of every change to an app's [`info`](Self::info): a check
    /// finished, a version staged or applied, an app added.
    pub fn subscribe(&self) -> broadcast::Receiver<PublicKey> {
        self.changes.subscribe()
    }

    /// Adds the app behind `link` and returns its host, `<key>.alt`. If
    /// it is installed already (on disk, from an earlier run) that version
    /// is used without going online, and an update check follows on the
    /// first page load. Otherwise the manifest is fetched from the source,
    /// must be signed by the link's key, and every file is fetched and
    /// verified before the app is added. A link without a source only
    /// adds an app that is installed ([`SignedAppError::NoSource`]
    /// otherwise). From a computer sharing the app, the device then says
    /// it has it.
    ///
    /// An app that is added already is left as it is: another source is
    /// [`update_from`](Self::update_from)'s, which checks it first.
    pub async fn add(&self, link: &AppLink) -> Result<String, SignedAppError> {
        let id = link.publisher;
        let _adding = self.adding.lock().await;
        if self.app(id).is_some() {
            return Ok(host_for(id));
        }
        let dir = self.dir.join(id.to_z32());
        let source = Source::of(link);
        let app = match load(&dir, id, source.clone(), self.changes.clone())? {
            Some(app) => {
                info!(app = %id.fmt_short(), version = app.state().current.version(), "signed app loaded");
                app
            }
            None => {
                let source =
                    source.ok_or_else(|| SignedAppError::NoSource(id.fmt_short().to_string()))?;
                let fetcher = self.open(id, &source).await?;
                let (manifest, validators) = fetcher.manifest(&self.http, id, None).await?;
                let manifest = manifest.expect("no validators sent");
                fs::create_dir_all(dir.join(FILES))?;
                self.fetch_files(id, &fetcher, &manifest, &dir).await?;
                write_atomic(&dir.join(CURRENT), manifest.as_bytes())?;
                info!(app = %id.fmt_short(), version = manifest.version(), "signed app installed");
                fetcher.done(manifest.version());
                let app = App::new(
                    id,
                    dir,
                    self.changes.clone(),
                    Some(source.clone()),
                    Arc::new(manifest),
                    None,
                );
                {
                    let mut state = app.state();
                    state.validators.insert(source.key(), validators);
                    state.last_ok_ms = Some(now_ms());
                    app.save_source(&state);
                }
                app
            }
        };
        let app = Arc::new(app);
        app.delete_unused().await;
        lock(&self.apps).insert(id, app);
        self.changes.send(id).ok();
        Ok(host_for(id))
    }

    /// The escape hatch: fetches the app's manifest from `source`, one
    /// the user gives (an add link's, for an app the phone has). If it is
    /// signed by the app's key and its version is at least the app's
    /// newest, `source` becomes the remembered source, and a newer version
    /// is staged. Otherwise nothing changes: an old release (a stale
    /// mirror, say) would hold the app back ([`SignedAppError::Older`]).
    ///
    /// A computer sharing the app is told the device has its version, so
    /// scanning its code again on a device that has the app says so there.
    pub async fn update_from(
        &self,
        id: PublicKey,
        source: impl Into<Source>,
    ) -> Result<UpdateCheck, SignedAppError> {
        let source = source.into();
        let app = self
            .app(id)
            .ok_or_else(|| SignedAppError::NotAdded(id.fmt_short().to_string()))?;
        let result = async {
            let fetcher = self.open(id, &source).await?;
            let (manifest, validators) = fetcher.manifest(&self.http, id, None).await?;
            let manifest = manifest.expect("no validators sent");
            let have = app.state().newest();
            let version = manifest.version();
            if version < have {
                return Err(SignedAppError::Older {
                    from: source.to_string(),
                    version,
                    have,
                });
            }
            let check = if version > have {
                self.stage(&app, manifest, Files::Fetch(fetcher.clone()))
                    .await?
            } else {
                UpdateCheck::UpToDate {
                    version: app.state().newest(),
                }
            };
            fetcher.done(version);
            let mut state = app.state();
            info!(app = %id.fmt_short(), %source, "source given");
            state.validators.insert(source.key(), validators);
            state.src = Some(source);
            Ok(check)
        }
        .await;
        // A source that doesn't work leaves the app as it was, its last
        // check included: the caller shows the error.
        if result.is_ok() {
            self.record(&app, &result, Vec::new());
        }
        result
    }

    /// Adds the app in the bundle at `path` (see [`Bundle`]), by whichever
    /// key signed it, and returns its host, `<key>.alt`. A new app is
    /// installed from the bundle alone and has no source. For an app the
    /// phone has, the bundle is an update: a higher version is extracted
    /// and applies at the next page load, as one from its source would,
    /// and its source (if any) stays.
    pub async fn add_bundle(&self, path: &Path) -> Result<(String, BundleAdded), SignedAppError> {
        let path = path.to_owned();
        let bundle = blocking(move || Bundle::open(&path)).await?;
        let manifest = bundle.manifest().clone();
        let (id, version) = (manifest.publisher(), manifest.version());
        let host = host_for(id);
        let _adding = self.adding.lock().await;
        let app = match self.app(id) {
            Some(app) => app,
            None => {
                let dir = self.dir.join(id.to_z32());
                let app = match load(&dir, id, None, self.changes.clone())? {
                    // On disk but not added (dropped from the app list):
                    // the bundle updates it as below.
                    Some(app) => app,
                    None => {
                        let mut bundle = bundle;
                        let files = dir.join(FILES);
                        blocking(move || bundle.extract(&files)).await?;
                        write_atomic(&dir.join(CURRENT), manifest.as_bytes())?;
                        info!(app = %id.fmt_short(), version, "signed app installed from a bundle");
                        let app = Arc::new(App::new(
                            id,
                            dir,
                            self.changes.clone(),
                            None,
                            Arc::new(manifest),
                            None,
                        ));
                        {
                            let mut state = app.state();
                            state.last_ok_ms = Some(now_ms());
                            app.save_source(&state);
                        }
                        app.delete_unused().await;
                        lock(&self.apps).insert(id, app);
                        self.changes.send(id).ok();
                        return Ok((host, BundleAdded::Installed { version }));
                    }
                };
                let app = Arc::new(app);
                app.delete_unused().await;
                lock(&self.apps).insert(id, app.clone());
                app
            }
        };
        let added = match self.stage(&app, manifest, Files::Bundle(bundle)).await? {
            UpdateCheck::UpToDate { version } => BundleAdded::UpToDate { version },
            UpdateCheck::Staged { version } => BundleAdded::Staged { version },
        };
        self.changes.send(id).ok();
        Ok((host, added))
    }

    /// Unregisters the app and deletes its files. Returns whether it was
    /// added.
    pub fn remove(&self, id: PublicKey) -> bool {
        let Some(app) = lock(&self.apps).remove(&id) else {
            return false;
        };
        if let Err(e) = fs::remove_dir_all(&app.dir) {
            warn!(app = %id.fmt_short(), "deleting its files: {e}");
        }
        true
    }

    /// Whether `id` is an added signed app.
    pub fn contains(&self, id: PublicKey) -> bool {
        lock(&self.apps).contains_key(&id)
    }

    /// Every added app's host, in no particular order.
    pub fn hosts(&self) -> Vec<String> {
        lock(&self.apps).keys().map(|id| host_for(*id)).collect()
    }

    pub fn info(&self, id: PublicKey) -> Option<AppInfo> {
        let app = self.app(id)?;
        let state = app.state();
        Some(AppInfo {
            version: state.current.version(),
            staged: state.staged.as_ref().map(|m| m.version()),
            source: state.sources().into_iter().next_back(),
            last_check: state.last_check.clone(),
            last_ok_ms: state.last_ok_ms,
        })
    }

    /// Fetches the app's manifest and, if it is newer than what the phone
    /// has, its new files. A newer version applies at the next page load.
    /// A manifest by another key, or with a version that isn't higher, is
    /// ignored (the second one isn't an error: caches can lag).
    pub async fn check_update(&self, id: PublicKey) -> Result<UpdateCheck, SignedAppError> {
        let app = self
            .app(id)
            .ok_or_else(|| SignedAppError::NotAdded(id.fmt_short().to_string()))?;
        let mut warnings = Vec::new();
        let result = {
            app.state().checking = true;
            let _checking = Checking(&app);
            self.update(&app, &mut warnings).await
        };
        match &result {
            Ok(check) => debug!(app = %id.fmt_short(), ?check, "update check"),
            Err(e) => warn!(app = %id.fmt_short(), "update check failed: {e}"),
        }
        self.record(&app, &result, warnings);
        result
    }

    /// Keeps a check's result (see [`AppInfo::last_check`]) and tells
    /// subscribers.
    fn record(
        &self,
        app: &Arc<App>,
        result: &Result<UpdateCheck, SignedAppError>,
        warnings: Vec<String>,
    ) {
        if !self.is_added(app) {
            return;
        }
        let at_ms = now_ms();
        let outcome = match result {
            Ok(UpdateCheck::UpToDate { version }) => CheckOutcome::UpToDate { version: *version },
            Ok(UpdateCheck::Staged { version }) => CheckOutcome::Staged { version: *version },
            Err(e) => CheckOutcome::Failed {
                kind: e.kind(),
                detail: e.to_string(),
            },
        };
        {
            let mut state = app.state();
            if result.is_ok() {
                state.last_ok_ms = Some(at_ms);
            }
            state.last_check = Some(LastCheck {
                at_ms,
                outcome,
                warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
            });
            app.save_source(&state);
        }
        self.changes.send(app.id).ok();
    }

    /// Asks the app's sources (see the [module docs](self)) and stages
    /// the newest version, if it is newer than what the app has.
    async fn update(
        &self,
        app: &Arc<App>,
        warnings: &mut Vec<String>,
    ) -> Result<UpdateCheck, SignedAppError> {
        let (sources, validators, newest) = {
            let mut state = app.state();
            state.check_started = Some(Instant::now());
            (state.sources(), state.validators.clone(), state.newest())
        };
        if sources.is_empty() {
            return Err(SignedAppError::NoSource(app.id.fmt_short().to_string()));
        }
        let mut answers = Vec::new();
        let mut errors = Vec::new();
        for src in sources {
            // Not for a version above what the app has: that one wasn't
            // kept after all (its files went missing).
            let sent = validators.get(&src.key()).filter(|v| v.version <= newest);
            let answer = async {
                let fetcher = self.open(app.id, &src).await?;
                let (manifest, validators) = fetcher.manifest(&self.http, app.id, sent).await?;
                Ok::<_, SignedAppError>((manifest, validators, fetcher))
            };
            match answer.await {
                Ok((manifest, validators, fetcher)) => {
                    answers.push((src, manifest, validators, fetcher));
                }
                Err(e) => {
                    warn!(app = %app.id.fmt_short(), %src, "source: {e}");
                    warnings.push(format!("{src}: {e}"));
                    errors.push(e);
                }
            }
        }
        // The newest answer; the declared source's on a tie.
        let mut best: Option<usize> = None;
        for (i, (_, _, v, _)) in answers.iter().enumerate() {
            if best.is_none_or(|b| v.version > answers[b].2.version) {
                best = Some(i);
            }
        }
        let Some(best) = best else {
            warnings.clear();
            return Err(errors.remove(0));
        };
        let (src, manifest, _, fetcher) = answers[best].clone();
        let check = match manifest {
            Some(manifest) if manifest.version() > newest => {
                let check = self
                    .stage(app, manifest, Files::Fetch(fetcher.clone()))
                    .await?;
                if let UpdateCheck::Staged { version } = check {
                    fetcher.done(version);
                }
                check
            }
            _ => UpdateCheck::UpToDate { version: newest },
        };
        // Done with every answer: an unchanged one is a 304 next time.
        let mut state = app.state();
        for (src, _, validators, _) in &answers {
            state.validators.insert(src.key(), validators.clone());
        }
        if answers[best].2.version >= state.newest() && state.src.as_ref() != Some(&src) {
            info!(app = %app.id.fmt_short(), %src, "source switched");
            state.src = Some(src);
        }
        app.save_source(&state);
        Ok(check)
    }

    /// Makes `manifest` (signed by the app's key) the app's staged
    /// version, with its files from `from`, if it is newer than what the
    /// app has.
    async fn stage(
        &self,
        app: &Arc<App>,
        manifest: SignedManifest,
        from: Files,
    ) -> Result<UpdateCheck, SignedAppError> {
        let _files = app.files.lock().await;
        let newest = app.state().newest();
        if manifest.version() <= newest {
            if manifest.version() < newest {
                info!(app = %app.id.fmt_short(), got = manifest.version(), have = newest, "older version offered");
            }
            return Ok(UpdateCheck::UpToDate { version: newest });
        }
        let fetched = match from {
            Files::Fetch(fetcher) => {
                self.fetch_files(app.id, &fetcher, &manifest, &app.dir)
                    .await
            }
            Files::Bundle(mut bundle) => {
                let files = app.dir.join(FILES);
                blocking(move || bundle.extract(&files)).await
            }
        };
        if !self.is_added(app) {
            // Removed meanwhile: the fetch may have made the directory
            // again (unless it was added again since, and it's in use).
            if !self.contains(app.id) {
                fs::remove_dir_all(&app.dir).ok();
            }
            return Err(SignedAppError::NotAdded(app.id.fmt_short().to_string()));
        }
        fetched?;
        let version = manifest.version();
        {
            // Under the state lock, as applying renames the file.
            let mut state = app.state();
            write_atomic(&app.dir.join(STAGED), manifest.as_bytes())?;
            state.staged = Some(Arc::new(manifest));
        }
        info!(app = %app.id.fmt_short(), version, "update ready for the next page load");
        drop(_files);
        app.delete_unused().await;
        Ok(UpdateCheck::Staged { version })
    }

    /// A stream to the app's file server, if `id` is an added signed app.
    pub fn connect(self: &Arc<Self>, id: PublicKey) -> Option<BoxStream> {
        let app = self.app(id)?;
        let (client, server) = tokio::io::duplex(64 * 1024);
        let apps = self.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                let (apps, app) = (apps.clone(), app.clone());
                async move { Ok::<_, Infallible>(apps.respond(&app, req).await) }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server), service);
            if let Err(e) = conn.await {
                debug!("signed app connection: {e}");
            }
        });
        Some(Box::new(client))
    }

    fn app(&self, id: PublicKey) -> Option<Arc<App>> {
        lock(&self.apps).get(&id).cloned()
    }

    fn is_added(&self, app: &Arc<App>) -> bool {
        lock(&self.apps)
            .get(&app.id)
            .is_some_and(|a| Arc::ptr_eq(a, app))
    }

    async fn respond(
        self: &Arc<Self>,
        app: &Arc<App>,
        req: Request<Incoming>,
    ) -> Response<Full<Bytes>> {
        if req.method() != Method::GET && req.method() != Method::HEAD {
            let mut res = text(StatusCode::METHOD_NOT_ALLOWED, "Only GET and HEAD.\n");
            res.headers_mut()
                .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
            return res;
        }
        let navigation = is_navigation(&req);
        if is_page_load(&req) {
            app.apply_staged();
            self.check_in_background(app);
        }
        let current = app.state().current.clone();
        let Some(path) = decode_path(req.uri().path()) else {
            return text(StatusCode::NOT_FOUND, "Not found.\n");
        };
        if path.strip_prefix('/') == Some(MANIFEST_FILE) {
            let file = FileEntry::of(current.as_bytes());
            return file_response(
                &req,
                file,
                "text/plain; charset=utf-8",
                Bytes::copy_from_slice(current.as_bytes()),
            );
        }
        let Some(resolved) = current.manifest().resolve(&path, navigation) else {
            return text(StatusCode::NOT_FOUND, "Not found.\n");
        };
        let content_type = content_type(resolved.path);
        if etag_matches(&req, &resolved.file) {
            return file_response(&req, resolved.file, content_type, Bytes::new());
        }
        match tokio::fs::read(app.file_path(&resolved.file)).await {
            Ok(bytes) => file_response(&req, resolved.file, content_type, bytes.into()),
            Err(e) => {
                warn!(app = %app.id.fmt_short(), path = resolved.path, "reading: {e}");
                text(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Couldn't read the file.\n",
                )
            }
        }
    }

    /// Starts an update check if the app has a source and none started
    /// within [`UPDATE_INTERVAL`], or for an app shared from a computer,
    /// if none is running.
    fn check_in_background(self: &Arc<Self>, app: &Arc<App>) {
        {
            let mut state = app.state();
            let sources = state.sources();
            let due = if sources.iter().any(Source::is_shared) {
                !state.checking
            } else {
                state
                    .check_started
                    .is_none_or(|t| t.elapsed() >= UPDATE_INTERVAL)
            };
            if sources.is_empty() || !due {
                return;
            }
            state.check_started = Some(Instant::now());
            state.checking = true;
        }
        let (apps, id) = (self.clone(), app.id);
        tokio::spawn(async move {
            apps.check_update(id).await.ok();
        });
    }

    /// Ready to fetch from `source`: for a computer sharing app `id`,
    /// connected to it, on an endpoint of its own.
    async fn open(&self, id: PublicKey, source: &Source) -> Result<Fetcher, SignedAppError> {
        let secret = match source {
            Source::Url(src) => return Ok(Fetcher::Url(src.clone())),
            Source::Shared(secret) => *secret,
        };
        let endpoint = (self.dial)()
            .bind()
            .await
            .map_err(|e| SignedAppError::Fetch {
                url: format!("{} (shared)", host_for(id)),
                error: format!("{e:#}"),
            })?;
        let closing = Arc::new(CloseOnDrop(endpoint.clone()));
        let client = ShareClient::connect(&endpoint, id, secret).await?;
        Ok(Fetcher::Shared {
            client,
            _closing: closing,
        })
    }

    /// Fetches every file of `manifest` that isn't in `dir` yet, verified.
    async fn fetch_files(
        &self,
        id: PublicKey,
        from: &Fetcher,
        manifest: &SignedManifest,
        dir: &Path,
    ) -> Result<(), SignedAppError> {
        let files = dir.join(FILES);
        fs::create_dir_all(&files)?;
        // A computer sharing the app serves each file (a bundle it names
        // would be its own business).
        if let (Some(name), Fetcher::Url(src)) = (&manifest.manifest().bundle, from) {
            return self.fetch_bundle(id, src, name, manifest, dir).await;
        }
        let mut wanted: HashMap<FileEntry, &str> = HashMap::new();
        for (path, file) in &manifest.manifest().files {
            if !files.join(file.hex()).exists() {
                wanted.entry(*file).or_insert(path);
            }
        }
        if wanted.is_empty() {
            return Ok(());
        }
        debug!(app = %id.fmt_short(), count = wanted.len(), "fetching files");
        let limit = Arc::new(Semaphore::new(PARALLEL_FETCHES));
        let mut tasks = JoinSet::new();
        for (file, path) in wanted {
            let (from, http, limit, files, path) = (
                from.clone(),
                self.http.clone(),
                limit.clone(),
                files.clone(),
                path.to_owned(),
            );
            tasks.spawn(async move {
                let _permit = limit.acquire_owned().await.expect("never closed");
                fetch_file(&from, &http, id, &path, file, &files).await
            });
        }
        while let Some(result) = tasks.join_next().await {
            // Dropping the set on an error cancels the other fetches.
            result.map_err(|e| SignedAppError::Io(io::Error::other(e)))??;
        }
        Ok(())
    }
}

impl SignedApps {
    /// Fetches the bundle `name` from `src` and extracts the files of
    /// `manifest` that `dir` lacks. The bundle's manifest must be
    /// `manifest`, byte for byte. For an update, only the entries needed,
    /// if the source answers ranges (see [`ranged`](crate::ranged)).
    async fn fetch_bundle(
        &self,
        id: PublicKey,
        src: &Url,
        name: &str,
        manifest: &SignedManifest,
        dir: &Path,
    ) -> Result<(), SignedAppError> {
        let listed = bundle::listed(manifest);
        let wanted: Vec<String> = listed
            .iter()
            .filter(|(_, f)| !dir.join(FILES).join(f.hex()).exists())
            .map(|(path, _)| bundle::entry_name(path).to_owned())
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let url = src.join(name).map_err(|e| SignedAppError::Fetch {
            url: format!("{src}{name}"),
            error: e.to_string(),
        })?;
        debug!(app = %id.fmt_short(), %url, wanted = wanted.len(), "fetching the bundle");
        // A first install needs all of it.
        let wanted = (wanted.len() < listed.len()).then_some(wanted);
        let tmp = dir.join(format!("bundle.{:016x}.tmp", rand::random::<u64>()));
        let result = async {
            ranged::download(&self.http, &url, name, wanted, &tmp).await?;
            let (tmp, files, expected) = (tmp.clone(), dir.join(FILES), manifest.clone());
            let from = url.to_string();
            blocking(move || {
                let mut bundle = Bundle::open(&tmp)?;
                if bundle.manifest().as_bytes() != expected.as_bytes() {
                    return Err(SignedAppError::Incomplete { url: from });
                }
                bundle.extract(&files)
            })
            .await
        }
        .await;
        fs::remove_file(&tmp).ok();
        result
    }
}

/// Fetches and verifies the `kith.manifest` of the source at `src` (a
/// base URL, see [`AppLink::src`]), by whichever key signed it.
pub async fn fetch_manifest(src: &Url) -> Result<SignedManifest, SignedAppError> {
    let (manifest, _) = fetch_manifest_with(&http_client(), src, None, None).await?;
    Ok(manifest.expect("no validators sent"))
}

fn manifest_url(src: &Url) -> Url {
    src.join(MANIFEST_FILE)
        .expect("a file name joins any base URL")
}

/// The source's manifest, verified, and its validators; with `validators`
/// sent, `None` if it is unchanged since (a `304`).
async fn fetch_manifest_with(
    http: &reqwest::Client,
    src: &Url,
    expected: Option<PublicKey>,
    validators: Option<&Validators>,
) -> Result<(Option<SignedManifest>, Validators), SignedAppError> {
    let url = manifest_url(src);
    let mut body = Vec::new();
    let got = fetch(http, &url, MAX_MANIFEST_LEN as u64, validators, |chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    })
    .await
    .map_err(|e| e.for_path(MANIFEST_FILE))?;
    let Some(mut fresh) = got else {
        let unchanged = validators.expect("a 304 answers validators").clone();
        debug!(%url, "manifest unchanged");
        return Ok((None, unchanged));
    };
    let manifest =
        SignedManifest::verify(&body, expected).map_err(|error| SignedAppError::Manifest {
            from: url.to_string(),
            error,
        })?;
    fresh.version = manifest.version();
    Ok((Some(manifest), fresh))
}

/// Where [`SignedApps::stage`] gets a new version's files.
enum Files {
    Fetch(Fetcher),
    Bundle(Bundle),
}

/// A [`Source`] being fetched from, see [`SignedApps::open`]. Cheap to
/// clone.
#[derive(Clone)]
enum Fetcher {
    Url(Url),
    Shared {
        client: ShareClient,
        /// Closes the endpoint once every clone is done with it.
        _closing: Arc<CloseOnDrop>,
    },
}

impl Fetcher {
    /// The app's manifest, verified to be `id`'s, and its validators; with
    /// `validators` sent, `None` if it is unchanged since.
    async fn manifest(
        &self,
        http: &reqwest::Client,
        id: PublicKey,
        validators: Option<&Validators>,
    ) -> Result<(Option<SignedManifest>, Validators), SignedAppError> {
        let client = match self {
            Self::Url(src) => return fetch_manifest_with(http, src, Some(id), validators).await,
            Self::Shared { client, .. } => client,
        };
        let sent = validators.and_then(|v| v.etag.as_deref());
        let (manifest, etag) = client.manifest_unless(sent).await?;
        let version = match &manifest {
            Some(manifest) => manifest.version(),
            None => validators.expect("a 304 answers an ETag").version,
        };
        let validators = Validators {
            etag,
            last_modified: None,
            version,
        };
        Ok((manifest, validators))
    }

    /// Hands the body of app `id`'s file at `path` to `sink`.
    async fn file(
        &self,
        http: &reqwest::Client,
        id: PublicKey,
        path: &str,
        sink: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), SignedAppError> {
        let src = match self {
            Self::Url(src) => src,
            Self::Shared { client, .. } => return client.file(path, MAX_FILE_LEN, sink).await,
        };
        let url = Source::Url(src.clone())
            .link(id)
            .file_url(path)
            .ok_or_else(|| SignedAppError::Fetch {
                url: format!("{src}{path}"),
                error: "not a base URL".into(),
            })?;
        fetch(http, &url, MAX_FILE_LEN, None, sink)
            .await
            .map_err(|e| e.for_path(path))?;
        Ok(())
    }

    /// Tells a computer sharing the app that this device has `version`
    /// now, in the background: it only shows there.
    fn done(&self, version: u64) {
        let Self::Shared { client, .. } = self else {
            return;
        };
        let (client, keep) = (client.clone(), self.clone());
        tokio::spawn(async move {
            if let Err(e) = client.done(version).await {
                debug!("telling the computer sharing the app: {e}");
            }
            drop(keep);
        });
    }
}

/// Closes an endpoint when dropped.
struct CloseOnDrop(Endpoint);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let endpoint = self.0.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { endpoint.close().await });
        }
    }
}

/// Clears [`AppState::checking`] when a check ends, however it does.
struct Checking<'a>(&'a App);

impl Drop for Checking<'_> {
    fn drop(&mut self) {
        self.0.state().checking = false;
    }
}

/// Runs blocking file work (zip reading) off the runtime's threads.
pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, SignedAppError> + Send + 'static,
) -> Result<T, SignedAppError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| SignedAppError::Io(io::Error::other(e)))?
}

impl App {
    fn new(
        id: PublicKey,
        dir: PathBuf,
        changes: broadcast::Sender<PublicKey>,
        src: Option<Source>,
        current: Arc<SignedManifest>,
        staged: Option<Arc<SignedManifest>>,
    ) -> Self {
        Self {
            id,
            dir,
            changes,
            state: Mutex::new(AppState {
                src,
                validators: HashMap::new(),
                current,
                staged,
                check_started: None,
                checking: false,
                last_check: None,
                last_ok_ms: None,
            }),
            files: tokio::sync::Mutex::new(()),
        }
    }

    fn state(&self) -> MutexGuard<'_, AppState> {
        lock(&self.state)
    }

    fn file_path(&self, file: &FileEntry) -> PathBuf {
        self.dir.join(FILES).join(file.hex())
    }

    /// Writes `source.json` from `state` (best effort: losing it only
    /// costs a full check, or a source switch done again).
    fn save_source(&self, state: &AppState) {
        let file = SourceFile {
            src: state.src.as_ref().and_then(Source::url).cloned(),
            share: match state.src {
                Some(Source::Shared(secret)) => Some(secret),
                _ => None,
            },
            validators: state.validators.clone(),
            last_check: state.last_check.clone(),
            last_ok_ms: state.last_ok_ms,
        };
        let json = serde_json::to_vec_pretty(&file).expect("serializable");
        if let Err(e) = write_atomic(&self.dir.join(SOURCE), &json) {
            warn!(app = %self.id.fmt_short(), "saving its source: {e}");
        }
    }

    /// Switches to the staged version, if there is one. Its old files are
    /// deleted by the next [`delete_unused`](Self::delete_unused).
    fn apply_staged(self: &Arc<Self>) {
        let mut state = self.state();
        let Some(staged) = state.staged.clone() else {
            return;
        };
        if let Err(e) = fs::rename(self.dir.join(STAGED), self.dir.join(CURRENT)) {
            warn!(app = %self.id.fmt_short(), "applying version {}: {e}", staged.version());
            return;
        }
        info!(app = %self.id.fmt_short(), from = state.current.version(), to = staged.version(), "update applied");
        state.current = staged;
        state.staged = None;
        drop(state);
        self.changes.send(self.id).ok();
        let app = self.clone();
        tokio::spawn(async move { app.delete_unused().await });
    }

    /// Deletes files that neither the current nor the staged version lists,
    /// and leftovers of interrupted fetches.
    async fn delete_unused(&self) {
        let _files = self.files.lock().await;
        let keep: HashSet<String> = {
            let state = self.state();
            [Some(&state.current), state.staged.as_ref()]
                .into_iter()
                .flatten()
                .flat_map(|m| m.manifest().files.values().map(FileEntry::hex))
                .collect()
        };
        let Ok(entries) = fs::read_dir(self.dir.join(FILES)) else {
            return;
        };
        let mut deleted = 0;
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !keep.contains(name.to_string_lossy().as_ref())
                && fs::remove_file(entry.path()).is_ok()
            {
                deleted += 1;
            }
        }
        if deleted > 0 {
            debug!(app = %self.id.fmt_short(), deleted, "deleted old files");
        }
    }
}

impl AppState {
    fn newest(&self) -> u64 {
        self.staged.as_ref().unwrap_or(&self.current).version()
    }

    /// The sources to ask, at most two: the one the newest manifest
    /// declares, then the remembered one if it differs.
    fn sources(&self) -> Vec<Source> {
        let declared = self
            .staged
            .as_ref()
            .unwrap_or(&self.current)
            .manifest()
            .source_url();
        let mut sources: Vec<Source> = declared.into_iter().map(Source::Url).collect();
        if let Some(src) = &self.src
            && !sources.contains(src)
        {
            sources.push(src.clone());
        }
        sources
    }
}

/// The installed app in `dir`, if there is one whose files are all there.
/// Its source is the remembered one, else `src`.
fn load(
    dir: &Path,
    id: PublicKey,
    src: Option<Source>,
    changes: broadcast::Sender<PublicKey>,
) -> Result<Option<App>, SignedAppError> {
    let read = |name: &str| -> Result<Option<SignedManifest>, SignedAppError> {
        let raw = match fs::read(dir.join(name)) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let manifest = match SignedManifest::verify(&raw, Some(id)) {
            Ok(m) => m,
            Err(e) => {
                warn!(path = %dir.join(name).display(), "ignoring stored manifest: {e}");
                return Ok(None);
            }
        };
        let complete = manifest
            .manifest()
            .files
            .values()
            .all(|f| dir.join(FILES).join(f.hex()).exists());
        if !complete {
            warn!(path = %dir.join(name).display(), "files missing, ignoring stored manifest");
            return Ok(None);
        }
        Ok(Some(manifest))
    };
    let Some(current) = read(CURRENT)? else {
        return Ok(None);
    };
    let staged = read(STAGED)?.filter(|s| s.version() > current.version());
    let source: SourceFile = match fs::read(dir.join(SOURCE)) {
        Ok(raw) => serde_json::from_slice(&raw).unwrap_or_else(|e| {
            warn!(path = %dir.join(SOURCE).display(), "ignoring: {e}");
            SourceFile::default()
        }),
        Err(_) => SourceFile::default(),
    };
    let app = App::new(
        id,
        dir.to_owned(),
        changes,
        source
            .share
            .map(Source::Shared)
            .or(source.src.map(Source::Url))
            .or(src),
        Arc::new(current),
        staged.map(Arc::new),
    );
    {
        let mut state = app.state();
        state.validators = source.validators;
        state.last_check = source.last_check;
        state.last_ok_ms = source.last_ok_ms;
    }
    Ok(Some(app))
}

pub(crate) enum FetchError {
    Fetch { url: String, error: String },
    TooLarge,
    Io(io::Error),
}

impl FetchError {
    /// An answer other than the one asked for.
    pub(crate) fn status(url: &Url, response: &reqwest::Response) -> Self {
        Self::Fetch {
            url: url.to_string(),
            error: response.status().to_string(),
        }
    }

    pub(crate) fn for_path(self, path: &str) -> SignedAppError {
        match self {
            Self::Fetch { url, error } => SignedAppError::Fetch { url, error },
            Self::TooLarge => SignedAppError::TooLarge {
                path: path.to_owned(),
            },
            Self::Io(e) => SignedAppError::Io(e),
        }
    }
}

/// GETs `url` (redirects followed, caches bypassed) and hands the body to
/// `sink`, failing beyond `limit` bytes. With `validators`, a conditional
/// request: `None` if the server answers `304`. Otherwise the response's
/// validators (their `version` left 0).
async fn fetch(
    http: &reqwest::Client,
    url: &Url,
    limit: u64,
    validators: Option<&Validators>,
    sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<Option<Validators>, FetchError> {
    let mut headers = Vec::new();
    if let Some(v) = validators {
        if let Some(etag) = &v.etag {
            headers.push((header::IF_NONE_MATCH, etag.clone()));
        }
        if let Some(modified) = &v.last_modified {
            headers.push((header::IF_MODIFIED_SINCE, modified.clone()));
        }
    }
    let response = send(http, url, headers).await?;
    if validators.is_some() && response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(FetchError::status(url, &response));
    }
    let fresh = Validators {
        etag: header_value(&response, header::ETAG),
        last_modified: header_value(&response, header::LAST_MODIFIED),
        version: 0,
    };
    read_body(url, response, limit, sink).await?;
    Ok(Some(fresh))
}

/// Sends a GET for `url` with `headers` (redirects followed, caches
/// bypassed).
pub(crate) async fn send(
    http: &reqwest::Client,
    url: &Url,
    headers: Vec<(header::HeaderName, String)>,
) -> Result<reqwest::Response, FetchError> {
    let mut request = http
        .get(url.clone())
        .header(header::CACHE_CONTROL, "no-cache");
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request.send().await.map_err(|e| FetchError::Fetch {
        url: url.to_string(),
        error: format!("{e:#}"),
    })
}

pub(crate) fn header_value(
    response: &reqwest::Response,
    name: header::HeaderName,
) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v: &HeaderValue| v.to_str().ok())
        .map(str::to_owned)
}

/// Hands `response`'s body (from `url`) to `sink`, failing beyond `limit`
/// bytes.
pub(crate) async fn read_body(
    url: &Url,
    mut response: reqwest::Response,
    limit: u64,
    mut sink: impl FnMut(&[u8]) -> io::Result<()>,
) -> Result<(), FetchError> {
    if response.content_length().is_some_and(|n| n > limit) {
        return Err(FetchError::TooLarge);
    }
    let mut len = 0u64;
    while let Some(chunk) = response.chunk().await.map_err(|e| FetchError::Fetch {
        url: url.to_string(),
        error: format!("{e:#}"),
    })? {
        len += chunk.len() as u64;
        if len > limit {
            return Err(FetchError::TooLarge);
        }
        sink(&chunk).map_err(FetchError::Io)?;
    }
    Ok(())
}

/// Fetches app `id`'s file at `path` into `files/<hash>`, written to a
/// temporary file and renamed into place only if the hash matches.
async fn fetch_file(
    from: &Fetcher,
    http: &reqwest::Client,
    id: PublicKey,
    path: &str,
    file: FileEntry,
    files: &Path,
) -> Result<(), SignedAppError> {
    use sha2::{Digest, Sha256};
    let tmp = files.join(format!("{}.{:016x}.tmp", file.hex(), rand::random::<u64>()));
    let result = async {
        let mut out = fs::File::create(&tmp)?;
        let mut hash = Sha256::new();
        from.file(http, id, path, |chunk| {
            hash.update(chunk);
            out.write_all(chunk)
        })
        .await?;
        if <[u8; 32]>::from(hash.finalize()) != file.sha256 {
            return Err(SignedAppError::Hash {
                path: path.to_owned(),
            });
        }
        out.sync_all()?;
        fs::rename(&tmp, files.join(file.hex()))?;
        Ok(())
    }
    .await;
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result
}

/// Writes `path` all or nothing: a temporary file, then a rename.
fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result
}

fn http_client() -> reqwest::Client {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("ring supports the default versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .user_agent(concat!("kith/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()
        .expect("a valid client configuration")
}

/// A navigation: a page or frame load, which gets the fallback for an
/// unlisted path. `Sec-Fetch-Mode: navigate`, or without Fetch Metadata,
/// an `Accept` that asks for HTML.
fn is_navigation<B>(req: &Request<B>) -> bool {
    let headers = req.headers();
    match headers.get("sec-fetch-mode") {
        Some(mode) => mode == "navigate",
        None => headers
            .get(header::ACCEPT)
            .and_then(|a| a.to_str().ok())
            .is_some_and(|a| a.contains("text/html")),
    }
}

/// A top-level page load (`Sec-Fetch-Dest: document`), where an update
/// that is ready is applied. Without Fetch Metadata, any navigation.
pub fn is_page_load<B>(req: &Request<B>) -> bool {
    match req.headers().get("sec-fetch-dest") {
        Some(dest) => dest == "document",
        None => is_navigation(req),
    }
}

/// The request path, percent-decoded; `None` if it isn't UTF-8.
fn decode_path(path: &str) -> Option<String> {
    percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()
        .map(|p| p.into_owned())
}

fn etag(file: &FileEntry) -> String {
    format!("\"{}\"", file.hex())
}

fn etag_matches<B>(req: &Request<B>, file: &FileEntry) -> bool {
    let tag = etag(file);
    req.headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|t| {
            let t = t.trim();
            t == "*" || t.strip_prefix("W/").unwrap_or(t) == tag
        })
}

/// 200 with `body`, or 304 if the request's `If-None-Match` has the file.
fn file_response<B>(
    req: &Request<B>,
    file: FileEntry,
    content_type: &str,
    body: Bytes,
) -> Response<Full<Bytes>> {
    let not_modified = etag_matches(req, &file);
    let mut res = Response::new(if not_modified {
        Full::default()
    } else {
        Full::new(body)
    });
    if not_modified {
        *res.status_mut() = StatusCode::NOT_MODIFIED;
    }
    let headers = res.headers_mut();
    headers.insert(
        header::ETAG,
        etag(&file).parse().expect("hex is a valid header"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !not_modified {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type).expect("a valid content type"),
        );
    }
    res
}

fn text(status: StatusCode, body: &'static str) -> Response<Full<Bytes>> {
    let mut res = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *res.status_mut() = status;
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

/// The `Content-Type` for a file, by its extension.
pub fn content_type(path: &str) -> &'static str {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "txt" | "md" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// The tunnel's [`Connector`]: a signed app's origin is served by
/// [`SignedApps`], every other host goes to the [`IrohConnector`].
pub struct AppRouter {
    pub iroh: Arc<IrohConnector>,
    pub signed: Arc<SignedApps>,
}

impl AppRouter {
    /// Every host either side serves.
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts = self.iroh.hosts();
        hosts.extend(self.signed.hosts());
        hosts
    }
}

#[async_trait]
impl Connector for AppRouter {
    async fn connect(&self, host: &str, port: u16) -> Result<BoxStream, ConnectError> {
        if let Some(stream) = id_from_host(host).and_then(|id| self.signed.connect(id)) {
            return Ok(stream);
        }
        self.iroh.connect(host, port).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_types() {
        assert_eq!(content_type("/index.html"), "text/html; charset=utf-8");
        assert_eq!(
            content_type("/a.b/APP.JS"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(content_type("/x.wasm"), "application/wasm");
        assert_eq!(content_type("/README"), "application/octet-stream");
        assert_eq!(content_type("/.hidden"), "application/octet-stream");
    }

    #[test]
    fn request_kinds() {
        let req = |headers: &[(&str, &str)]| {
            let mut b = Request::builder();
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            b.body(()).unwrap()
        };
        let page = req(&[
            ("sec-fetch-mode", "navigate"),
            ("sec-fetch-dest", "document"),
        ]);
        assert!(is_navigation(&page) && is_page_load(&page));
        let frame = req(&[("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")]);
        assert!(is_navigation(&frame) && !is_page_load(&frame));
        let fetch = req(&[
            ("sec-fetch-mode", "cors"),
            ("sec-fetch-dest", "empty"),
            ("accept", "text/html"),
        ]);
        assert!(!is_navigation(&fetch) && !is_page_load(&fetch));
        let old = req(&[("accept", "text/html,application/xhtml+xml")]);
        assert!(is_navigation(&old) && is_page_load(&old));
        assert!(!is_navigation(&req(&[])));
    }

    #[test]
    fn etags() {
        let file = FileEntry::of(b"x");
        let req = |v: &str| {
            Request::builder()
                .header(header::IF_NONE_MATCH, v)
                .body(())
                .unwrap()
        };
        let tag = etag(&file);
        assert!(etag_matches(&req(&tag), &file));
        assert!(etag_matches(&req(&format!("\"a\", W/{tag}")), &file));
        assert!(etag_matches(&req("*"), &file));
        assert!(!etag_matches(&req("\"other\""), &file));
    }
}
