//! The app list: every app the user added, with its backends, the manifest
//! last seen and its icons, kept by the tunnel so every platform's shell
//! shares one implementation.
//!
//! On disk, in the tunnel's storage directory:
//!
//! ```text
//! apps.json              the list (see below)
//! icons/<host>/<kind>-<hash>.png   each app's downloaded icons (icons.rs)
//! ```
//!
//! `apps.json`, as the Android app kept it before:
//!
//! ```text
//! {"version": 3, "apps": [{"host": "<z32>.alt", "link": "kith://add?ticket=…",
//!                          "name": "Notes", "named": true, "added": 1760000000000,
//!                          "lastOpened": 1760000100000, "lastSeen": 1760000200000,
//!                          "showBar": false,
//!                          "manifest": {"name": "Notes", "display": "standalone",
//!                                       "themeColor": "#1b5e20", "icon": {"src": "https://…/icon.png",
//!                                       "size": 192, "file": "any-1a2b3c4d.png"}, …},
//!           "backends": [{"host": "<z32>.<z32>.alt", "link": "kith://add?ticket=…",
//!                         "name": "Home", "added": 1760000300000}]}]}
//! ```
//!
//! (see [`AppManifest::to_cache`]). Version 1 had only host, link, name and
//! added; its names count as the user's unless they are the default.
//! Version 3 added backends. A bad entry loses only itself (a bad backend
//! or manifest only that). Writes replace the file atomically.
//!
//! [`Apps`] keeps the list and the tunnel in step: adding saves only what
//! the tunnel took, removing unregisters every host of the app. It fetches
//! manifests and icons itself, through the tunnel ([`crate::fetch`]):
//! right after adding an app, the first time its window opens in this
//! process, and when a page reports a manifest that changed. When a
//! connection last worked is saved too, soon after it changes and every
//! few minutes while connected, not on every change.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::runtime::Handle;
use tokio::sync::{broadcast, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{error, info, warn};
use tunnel_core::kith_proto::AppLink;
use tunnel_core::{AppRouter, ConnectionState as CoreState, IrohConnector, TargetId, id_from_host};

use crate::monogram::{GeneratedIcon, generated_icon};
use crate::web_manifest::{AppManifest, Display, IconKind, origin_of};
use crate::{
    BundleResult, LinkInfo, Registry, TunnelError, epoch_ms, fetch, icons, inspect_bundle,
    inspect_link, lock,
};

const FILE_NAME: &str = "apps.json";
const VERSION: u32 = 3;
/// When a connection last worked is saved this long after it changes,
/// with any other changes by then.
const SEEN_SAVE_DELAY: Duration = Duration::from_secs(15);
/// While connected nothing is reported, so connected apps count as seen
/// now this often: a process that is killed loses at most this much.
const SEEN_REFRESH: Duration = Duration::from_secs(5 * 60);

/// An app on the list.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SavedApp {
    /// `<endpoint id>.alt`: the app's origin, and its key on the list.
    pub host: String,
    /// The `kith://add` link to add it again on each start, without the
    /// invite (spent once the app was added).
    pub link: String,
    /// The name the user typed when adding it if [`named`](Self::named),
    /// else the default. What to show is [`label`](Self::label).
    pub name: String,
    /// The user chose [`name`](Self::name): it wins over the manifest's.
    pub named: bool,
    /// When it was added (ms since the Unix epoch).
    pub added_ms: i64,
    /// The app's manifest as last fetched (kept, so the list works
    /// offline).
    #[uniffi(default)]
    pub manifest: Option<AppManifest>,
    /// "Show navigation bar": the user's override; `None` follows the
    /// manifest.
    #[uniffi(default)]
    pub show_bar: Option<bool>,
    /// When its window was last opened (ms since the Unix epoch).
    #[uniffi(default)]
    pub last_opened_ms: Option<i64>,
    /// When a connection to its server last worked (ms since the Unix
    /// epoch), as last saved: across restarts, unlike
    /// [`ServerState::last_connected_ms`](crate::ServerState).
    #[uniffi(default)]
    pub last_seen_ms: Option<i64>,
    /// The servers the app's pages talk to besides its own, in the order
    /// added.
    #[uniffi(default)]
    pub backends: Vec<SavedBackend>,

    // Derived from the above, for every shell to show the same.
    /// The endpoint id (a signed app's publisher key) in z-base-32.
    pub endpoint_id: String,
    /// [`fingerprint`] of the endpoint id.
    pub fingerprint: String,
    /// A signed app: served from files the phone keeps, rather than by a
    /// server. It has no connection of its own (its backends do).
    pub signed: bool,
    /// A signed app installed from a `.kith` file: no source to update
    /// from or install again from.
    pub local: bool,
    /// Shown in the list and on the window; never the hostname: the
    /// user's name, else the manifest's name or short name, else the
    /// default.
    pub label: String,
    /// For short labels (a shortcut's): like `label`, preferring the
    /// manifest's short name.
    pub short_label: String,
    /// The manifest's effective display mode (browser without one).
    pub display: Display,
    /// Whether the window shows a navigation bar: the user's override,
    /// else the display mode's.
    pub bar_shown: bool,
    /// Where the window starts: the manifest's start_url, else `/`.
    pub start_url: String,
    /// The downloaded icon (PNG, at most 256 px a side), if there is one.
    #[uniffi(default)]
    pub icon_path: Option<String>,
    /// The downloaded maskable icon, if there is one.
    #[uniffi(default)]
    pub maskable_path: Option<String>,
    /// The icon to show without a downloaded one.
    pub generated_icon: GeneratedIcon,
}

/// A server an app's pages use besides the app's own: reached at
/// `<backend id>.<app id>.alt`, with the phone's identity for this (app,
/// backend) pair. See docs/design.md, "Backends".
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct SavedBackend {
    /// `<backend id>.<app id>.alt`: its origin, and its key in the app's
    /// list.
    pub host: String,
    /// The `kith://add` link to add it again on each start, without the
    /// invite.
    pub link: String,
    /// What the user called it, if they did.
    pub name: Option<String>,
    /// When it was added (ms since the Unix epoch).
    pub added_ms: i64,
    /// The backend's endpoint id in z-base-32.
    pub endpoint_id: String,
    pub fingerprint: String,
    /// The name, else "Server <fingerprint>".
    pub label: String,
}

/// What [`Tunnel::add_app`](crate::Tunnel::add_app) and
/// [`Tunnel::add_app_bundle`](crate::Tunnel::add_app_bundle) did.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AddedApp {
    pub app: SavedApp,
    /// The app is new on the list (otherwise it was there already, and
    /// is returned as it is, after pairing again if the link had an
    /// invite).
    pub added: bool,
    /// From a bundle: a newer version than the phone had is served from
    /// the next page load on.
    pub staged: bool,
}

/// The first 8 characters of a z-base-32 endpoint id, in two groups:
/// enough to compare with what the server shows.
#[uniffi::export]
pub fn fingerprint(endpoint_id: String) -> String {
    let head: Vec<char> = endpoint_id.chars().take(8).collect();
    head.chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// The name of an app the user didn't name, before its manifest is known.
#[uniffi::export]
pub fn default_name(endpoint_id: String) -> String {
    format!("App {}", fingerprint(endpoint_id))
}

/// The app list kept in `storage_dir` (the one given to
/// [`Tunnel::new`](crate::Tunnel::new)), read without a tunnel: for a
/// window's first frame, before the tunnel is up. Blocking (reads a small
/// file).
#[uniffi::export]
pub fn load_apps(storage_dir: String) -> Vec<SavedApp> {
    let storage = Path::new(&storage_dir);
    let icons = storage.join("icons");
    read(&storage.join(FILE_NAME))
        .iter()
        .map(|e| e.view(&icons))
        .collect()
}

/// An app as stored.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub host: String,
    pub link: String,
    pub name: String,
    pub named: bool,
    pub added_ms: i64,
    pub manifest: Option<AppManifest>,
    pub show_bar: Option<bool>,
    pub last_opened_ms: Option<i64>,
    pub last_seen_ms: Option<i64>,
    pub backends: Vec<BackendEntry>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct BackendEntry {
    pub host: String,
    pub link: String,
    pub name: Option<String>,
    pub added_ms: i64,
}

impl Entry {
    fn endpoint_id(&self) -> &str {
        self.host.strip_suffix(".alt").unwrap_or(&self.host)
    }

    fn icon_path(&self, icons: &Path, kind: IconKind) -> Option<String> {
        let file = self.manifest.as_ref()?.icon(kind)?.file.as_deref()?;
        let path = icons.join(&self.host).join(file);
        path.is_file().then(|| path.to_string_lossy().into_owned())
    }

    fn view(&self, icons: &Path) -> SavedApp {
        let manifest = self.manifest.as_ref();
        let names = |first: Option<&String>, second: Option<&String>| {
            if self.named {
                self.name.clone()
            } else {
                first.or(second).unwrap_or(&self.name).clone()
            }
        };
        let name = manifest.and_then(|m| m.name.as_ref());
        let short_name = manifest.and_then(|m| m.short_name.as_ref());
        let display = manifest.map_or(Display::Browser, AppManifest::effective_display);
        let signed = self.link.starts_with("kith://add?app=");
        let label = names(name, short_name);
        SavedApp {
            host: self.host.clone(),
            link: self.link.clone(),
            name: self.name.clone(),
            named: self.named,
            added_ms: self.added_ms,
            manifest: self.manifest.clone(),
            show_bar: self.show_bar,
            last_opened_ms: self.last_opened_ms,
            last_seen_ms: self.last_seen_ms,
            backends: self.backends.iter().map(BackendEntry::view).collect(),
            endpoint_id: self.endpoint_id().to_owned(),
            fingerprint: fingerprint(self.endpoint_id().to_owned()),
            signed,
            local: signed && !self.link.contains("&src="),
            generated_icon: generated_icon(
                &label,
                self.endpoint_id(),
                manifest.and_then(|m| m.theme_color),
            ),
            label,
            short_label: names(short_name, name),
            display,
            bar_shown: self.show_bar.unwrap_or(display.has_bar()),
            start_url: manifest
                .and_then(|m| m.start_url.clone())
                .unwrap_or_else(|| format!("{}/", origin_of(&self.host))),
            icon_path: self.icon_path(icons, IconKind::Any),
            maskable_path: self.icon_path(icons, IconKind::Maskable),
        }
    }
}

impl BackendEntry {
    fn view(&self) -> SavedBackend {
        let endpoint_id = self.host.split('.').next().unwrap_or_default().to_owned();
        let fingerprint = fingerprint(endpoint_id.clone());
        SavedBackend {
            host: self.host.clone(),
            link: self.link.clone(),
            name: self.name.clone(),
            added_ms: self.added_ms,
            label: self
                .name
                .clone()
                .unwrap_or_else(|| format!("Server {fingerprint}")),
            endpoint_id,
            fingerprint,
        }
    }
}

/// The entries in the file at `path`; none if it doesn't exist.
fn read(path: &Path) -> Vec<Entry> {
    match fs::read_to_string(path) {
        Ok(text) => decode(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            error!("APP_STORE_UNREADABLE {}: {e}", path.display());
            Vec::new()
        }
    }
}

/// The apps in `text` (the file's contents), skipping (and logging)
/// entries that don't parse.
pub(crate) fn decode(text: &str) -> Vec<Entry> {
    let root: Value = match serde_json::from_str(text) {
        Ok(root) => root,
        Err(e) => {
            error!("APP_STORE_UNREADABLE: {e}");
            return Vec::new();
        }
    };
    let apps = root.get("apps").and_then(Value::as_array);
    let mut out: Vec<Entry> = Vec::new();
    for (i, app) in apps.into_iter().flatten().enumerate() {
        match decode_entry(app, i) {
            Ok(entry) if out.iter().any(|e| e.host == entry.host) => {
                warn!("APP_STORE_BAD_ENTRY {i}: {} again", entry.host);
            }
            Ok(entry) => out.push(entry),
            Err(why) => warn!("APP_STORE_BAD_ENTRY {i}: {why}"),
        }
    }
    out
}

fn string(json: &Value, key: &str) -> Result<String, String> {
    json.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("no {key}"))
}

fn int(json: &Value, key: &str) -> Option<i64> {
    json.get(key)?.as_i64()
}

fn decode_entry(app: &Value, i: usize) -> Result<Entry, String> {
    let host = string(app, "host")?;
    // The host names its icon directory too: only real app hosts.
    let id = id_from_host(&host).ok_or_else(|| format!("not an app host: {host:?}"))?;
    if tunnel_core::host_for(id) != host {
        return Err(format!("not a canonical app host: {host:?}"));
    }
    let name = string(app, "name")?;
    let named = match app.get("named").and_then(Value::as_bool) {
        Some(named) => named,
        None => name != default_name(id.to_z32()),
    };
    let backends = app.get("backends").and_then(Value::as_array);
    Ok(Entry {
        link: string(app, "link")?,
        added_ms: int(app, "added").ok_or("no added")?,
        named,
        name,
        manifest: app
            .get("manifest")
            .filter(|m| m.is_object())
            .map(|m| AppManifest::from_cache(m, &host)),
        show_bar: app.get("showBar").and_then(Value::as_bool),
        last_opened_ms: int(app, "lastOpened"),
        last_seen_ms: int(app, "lastSeen"),
        backends: backends
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(j, b)| {
                decode_backend(b, &host)
                    .inspect_err(|why| warn!("APP_STORE_BAD_BACKEND {i}/{j}: {why}"))
                    .ok()
            })
            .collect(),
        host,
    })
}

fn decode_backend(json: &Value, app_host: &str) -> Result<BackendEntry, String> {
    let host = string(json, "host")?;
    let of_app = TargetId::from_host(&host)
        .is_some_and(|t| !t.is_own() && t.host() == host && Some(t.app) == id_from_host(app_host));
    if !of_app {
        return Err(format!("not a backend of {app_host}: {host:?}"));
    }
    Ok(BackendEntry {
        link: string(json, "link")?,
        name: json.get("name").and_then(Value::as_str).map(str::to_owned),
        added_ms: int(json, "added").ok_or("no added")?,
        host,
    })
}

/// The file's contents for `apps`.
pub(crate) fn encode(apps: &[Entry]) -> String {
    let apps: Vec<Value> = apps
        .iter()
        .map(|app| {
            let mut out = json!({
                "host": app.host,
                "link": app.link,
                "name": app.name,
                "named": app.named,
                "added": app.added_ms,
            });
            if let Some(t) = app.last_opened_ms {
                out["lastOpened"] = t.into();
            }
            if let Some(t) = app.last_seen_ms {
                out["lastSeen"] = t.into();
            }
            if let Some(show) = app.show_bar {
                out["showBar"] = show.into();
            }
            if let Some(manifest) = &app.manifest {
                out["manifest"] = manifest.to_cache();
            }
            if !app.backends.is_empty() {
                out["backends"] = app
                    .backends
                    .iter()
                    .map(|b| {
                        let mut out = json!({"host": b.host, "link": b.link, "added": b.added_ms});
                        if let Some(name) = &b.name {
                            out["name"] = name.as_str().into();
                        }
                        out
                    })
                    .collect();
            }
            out
        })
        .collect();
    serde_json::to_string_pretty(&json!({"version": VERSION, "apps": apps})).expect("plain JSON")
}

/// The list, in memory and (with storage) in `apps.json`, and its views
/// for listeners.
pub(crate) struct AppList {
    file: Option<PathBuf>,
    icons: PathBuf,
    entries: Mutex<Vec<Entry>>,
    views: watch::Sender<Arc<Vec<SavedApp>>>,
}

impl AppList {
    /// The list in `storage` (none without), with icons there too, else
    /// in `scratch`.
    pub fn open(storage: Option<&Path>, scratch: &Path) -> Self {
        let file = storage.map(|s| s.join(FILE_NAME));
        let entries = file.as_deref().map(read).unwrap_or_default();
        let icons = storage.unwrap_or(scratch).join("icons");
        let views = entries.iter().map(|e| e.view(&icons)).collect();
        Self {
            file,
            icons,
            entries: Mutex::new(entries),
            views: watch::Sender::new(Arc::new(views)),
        }
    }

    pub fn entries(&self) -> Vec<Entry> {
        lock(&self.entries).clone()
    }

    pub fn find(&self, host: &str) -> Option<Entry> {
        lock(&self.entries).iter().find(|e| e.host == host).cloned()
    }

    pub fn view(&self, entry: &Entry) -> SavedApp {
        entry.view(&self.icons)
    }

    /// Every app as listeners see it, as of the last change.
    pub fn views(&self) -> Arc<Vec<SavedApp>> {
        self.views.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Vec<SavedApp>>> {
        self.views.subscribe()
    }

    /// `host`'s icon directory; `None` for what isn't an app host.
    pub fn icon_dir(&self, host: &str) -> Option<PathBuf> {
        let id = id_from_host(host)?;
        Some(self.icons.join(tunnel_core::host_for(id)))
    }

    /// Changes the list with `change` and, if it changed, saves it and
    /// tells listeners. Nothing changes if saving fails.
    pub fn change<R>(&self, change: impl FnOnce(&mut Vec<Entry>) -> R) -> Result<R, TunnelError> {
        let mut entries = lock(&self.entries);
        let mut next = entries.clone();
        let result = change(&mut next);
        if next != *entries {
            if let Some(file) = &self.file {
                write(file, &encode(&next))
                    .map_err(|e| TunnelError::other(format!("saving the app list: {e}")))?;
            }
            *entries = next;
            let views = entries.iter().map(|e| e.view(&self.icons)).collect();
            self.views.send_replace(Arc::new(views));
        }
        Ok(result)
    }

    /// Changes `host`'s entry with `change`, if it is on the list, and
    /// saves. Returns the entry before and after.
    pub fn update(
        &self,
        host: &str,
        change: impl FnOnce(&mut Entry),
    ) -> Result<Option<(Entry, Entry)>, TunnelError> {
        self.change(|entries| {
            let entry = entries.iter_mut().find(|e| e.host == host)?;
            let before = entry.clone();
            change(entry);
            Some((before, entry.clone()))
        })
    }
}

/// Writes `text` to `path` atomically (a temporary file, then a rename).
fn write(path: &Path, text: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

fn now_ms() -> i64 {
    epoch_ms(SystemTime::now())
}

fn trimmed(name: Option<String>) -> Option<String> {
    name.map(|n| n.trim().to_owned()).filter(|n| !n.is_empty())
}

/// The list together with the tunnel: what the shells call to change it.
/// Async methods run on the tunnel's runtime.
pub(crate) struct Apps {
    pub list: AppList,
    handle: Handle,
    registry: Registry,
    router: Arc<AppRouter>,
    /// Apps whose manifest was fetched in this process.
    refreshed: Mutex<HashSet<String>>,
    /// What pages last reported of each app's manifest.
    reported: Mutex<HashMap<String, String>>,
    /// Running manifest fetches, by host.
    fetching: Mutex<HashMap<String, JoinHandle<()>>>,
    /// One icon download at a time per app.
    icon_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Last-seen times newer than the list's, waiting to be saved.
    unsaved_seen: Mutex<HashMap<String, i64>>,
    saving_seen: AtomicBool,
    restored: watch::Sender<bool>,
}

impl Apps {
    pub fn new(list: AppList, handle: Handle, registry: Registry, router: Arc<AppRouter>) -> Self {
        Self {
            list,
            handle,
            registry,
            router,
            refreshed: Mutex::default(),
            reported: Mutex::default(),
            fetching: Mutex::default(),
            icon_locks: Mutex::default(),
            unsaved_seen: Mutex::default(),
            saving_seen: AtomicBool::new(false),
            restored: watch::Sender::new(false),
        }
    }

    /// Adds every saved app and backend to the tunnel (each on its own, so
    /// a bad entry only loses that host). Nothing is dialled yet: the
    /// links have no invites.
    pub async fn restore(&self) {
        let mut adds = JoinSet::new();
        for app in self.list.entries() {
            let registry = self.registry.clone();
            let (host, link) = (app.host.clone(), app.link.clone());
            adds.spawn(async move { (host, registry.add_link(&link).await.map(drop)) });
            for backend in app.backends {
                let registry = self.registry.clone();
                let app_host = app.host.clone();
                adds.spawn(async move {
                    let added = registry.add_backend(&app_host, &backend.link).await;
                    (backend.host, added.map(drop))
                });
            }
        }
        let total = adds.len();
        let mut failed = 0;
        while let Some(added) = adds.join_next().await {
            match added {
                Ok((_, Ok(()))) => {}
                Ok((host, Err(e))) => {
                    error!("RESTORE_FAILED {host}: {e}");
                    failed += 1;
                }
                Err(e) => {
                    error!("RESTORE_FAILED: {e}");
                    failed += 1;
                }
            }
        }
        info!("APPS_RESTORED {}/{total}", total - failed);
        self.restored.send_replace(true);
    }

    /// Waits until [`restore`](Self::restore) is done.
    pub async fn restored(&self) {
        self.restored.subscribe().wait_for(|done| *done).await.ok();
    }

    /// Adds an app from `link` (pairing if it carries an invite) and saves
    /// it, as `name` if the user named it. One that is saved already is
    /// returned as it is, after pairing again if the link has an invite.
    /// Then fetches its manifest in the background.
    pub async fn add(
        self: Arc<Self>,
        link: String,
        name: Option<String>,
    ) -> Result<AddedApp, TunnelError> {
        let info = inspect_link(link.clone())?;
        if let Some(saved) = self.list.find(&info.host) {
            if info.has_invite {
                self.registry.add_link(&link).await?;
                info!("APP_PAIRED_AGAIN host={}", saved.host);
            }
            return Ok(AddedApp {
                app: self.list.view(&saved),
                added: false,
                staged: false,
            });
        }
        let host = self.registry.add_link(&link).await?;
        let app = self.save_new(&host, &info, name)?;
        Ok(AddedApp {
            app,
            added: true,
            staged: false,
        })
    }

    /// Installs the signed app in the `.kith` bundle at `path`, or updates
    /// the saved one from it, and saves a new one as `name` if the user
    /// named it.
    pub async fn add_bundle(
        self: Arc<Self>,
        path: String,
        name: Option<String>,
    ) -> Result<AddedApp, TunnelError> {
        let inspect = path.clone();
        let info = tokio::task::spawn_blocking(move || inspect_bundle(inspect))
            .await
            .map_err(TunnelError::other)??
            .app;
        let result = self.registry.add_bundle(&path).await?;
        info!("BUNDLE_ADDED host={} {result:?}", info.host);
        let staged = matches!(result, BundleResult::Staged { .. });
        if let Some(saved) = self.list.find(&info.host) {
            return Ok(AddedApp {
                app: self.list.view(&saved),
                added: false,
                staged,
            });
        }
        let app = self.save_new(&info.host, &info, name)?;
        Ok(AddedApp {
            app,
            added: true,
            staged,
        })
    }

    /// Saves the app the tunnel just added at `host`.
    fn save_new(
        self: &Arc<Self>,
        host: &str,
        info: &LinkInfo,
        name: Option<String>,
    ) -> Result<SavedApp, TunnelError> {
        let name = trimmed(name);
        let entry = Entry {
            host: host.to_owned(),
            link: info.saved_link.clone(),
            named: name.is_some(),
            name: name.unwrap_or_else(|| info.default_name.clone()),
            added_ms: now_ms(),
            manifest: None,
            show_bar: None,
            last_opened_ms: None,
            last_seen_ms: None,
            backends: Vec::new(),
        };
        self.list.change(|entries| {
            entries.retain(|e| e.host != host);
            entries.push(entry.clone());
        })?;
        info!(
            "APP_ADDED host={host} name={} named={}",
            entry.name, entry.named
        );
        self.refresh(host);
        Ok(self.list.view(&entry))
    }

    /// Removes the app at `host` from the list and every host of it from
    /// the tunnel (or a signed app's files), and deletes its icons.
    /// Returns it as it was, if it was on the list. Call within the
    /// runtime.
    pub fn remove(&self, host: &str) -> Result<Option<SavedApp>, TunnelError> {
        let removed = self.list.change(|entries| {
            let i = entries.iter().position(|e| e.host == host)?;
            Some(entries.remove(i))
        })?;
        let removed = removed.map(|e| self.list.view(&e));
        if let Some(fetch) = lock(&self.fetching).remove(host) {
            fetch.abort();
        }
        lock(&self.refreshed).remove(host);
        lock(&self.reported).remove(host);
        lock(&self.unsaved_seen).remove(host);
        let hosts = self.registry.unregister_app(host);
        if let Some(dir) = self.list.icon_dir(host) {
            // An icon download in progress deletes it itself once it
            // finds the app gone.
            fs::remove_dir_all(dir).ok();
        }
        info!(%host, hosts, on_list = removed.is_some(), "app removed");
        Ok(removed)
    }

    /// Adds the server behind `link` as a backend of the app at `app_host`
    /// (pairing with the phone's identity for that pair if the link has
    /// an invite) and saves it, as `name` if given. One that is a backend
    /// of the app already is returned as it is, after pairing again if the
    /// link has an invite.
    pub async fn add_backend(
        &self,
        app_host: &str,
        link: &str,
        name: Option<String>,
    ) -> Result<SavedBackend, TunnelError> {
        let not_listed = || TunnelError::other(format!("{app_host} isn't on the list"));
        self.list.find(app_host).ok_or_else(not_listed)?;
        // Registers it in the tunnel (and pairs) before anything is saved.
        let host = self.registry.add_backend(app_host, link).await?;
        let saved_link = inspect_link(link.to_owned())?.saved_link;
        let app = self.list.find(app_host);
        if let Some(saved) = app
            .iter()
            .flat_map(|a| &a.backends)
            .find(|b| b.host == host)
        {
            info!("BACKEND_PAIRED_AGAIN host={host}");
            return Ok(saved.view());
        }
        let backend = BackendEntry {
            host: host.clone(),
            link: saved_link,
            name: trimmed(name),
            added_ms: now_ms(),
        };
        let saved = self.list.update(app_host, |app| {
            app.backends.retain(|b| b.host != host);
            app.backends.push(backend.clone());
        })?;
        let Some((_, after)) = saved else {
            // The app was removed meanwhile.
            self.registry.remove(&host);
            return Err(not_listed());
        };
        info!(
            "BACKEND_ADDED app={app_host} host={host} backends={}",
            after.backends.len()
        );
        Ok(backend.view())
    }

    /// Removes the backend at `host` from the app at `app_host`: from the
    /// list and the tunnel. Returns whether it was the app's. Call within
    /// the runtime.
    pub fn remove_backend(&self, app_host: &str, host: &str) -> Result<bool, TunnelError> {
        let of_app = TargetId::from_host(host)
            .is_some_and(|t| !t.is_own() && Some(t.app) == id_from_host(app_host));
        if !of_app {
            return Ok(false);
        }
        let saved = self
            .list
            .update(app_host, |app| app.backends.retain(|b| b.host != host))?;
        let removed = saved.is_some_and(|(before, after)| before != after);
        self.registry.remove(host);
        info!("BACKEND_REMOVED app={app_host} host={host}");
        Ok(removed)
    }

    /// The user's "show navigation bar" for `host`; `None` follows the
    /// manifest. Returns the app after, if it is on the list.
    pub fn set_show_bar(
        &self,
        host: &str,
        show: Option<bool>,
    ) -> Result<Option<SavedApp>, TunnelError> {
        let saved = self.list.update(host, |app| app.show_bar = show)?;
        Ok(saved.map(|(_, after)| self.list.view(&after)))
    }

    /// The window of `host` was opened: records when, and fetches its
    /// manifest if that hasn't happened in this process.
    pub fn opened(self: &Arc<Self>, host: &str) -> Result<Option<SavedApp>, TunnelError> {
        let saved = self
            .list
            .update(host, |app| app.last_opened_ms = Some(now_ms()))?;
        if saved.is_some() && !lock(&self.refreshed).contains(host) {
            self.refresh(host);
        }
        Ok(saved.map(|(_, after)| self.list.view(&after)))
    }

    /// A page of `host` loaded with `manifest` (anything that stands for
    /// its content, such as the browser's processed manifest): fetches the
    /// manifest again if it changed since the last report, or wasn't
    /// fetched in this process yet. Icons that are missing are fetched
    /// either way. If our fetch finds none, a manifest in Gecko's form
    /// ([`AppManifest::from_gecko`]) is kept instead.
    pub fn manifest_seen(self: &Arc<Self>, host: &str, manifest: String) {
        if self.list.find(host).is_none() {
            return;
        }
        let before = lock(&self.reported).insert(host.to_owned(), manifest.clone());
        let changed = before.is_some_and(|b| b != manifest);
        if changed || !lock(&self.refreshed).contains(host) {
            self.refresh(host);
        } else {
            let this = self.clone();
            let host = host.to_owned();
            self.handle
                .spawn(async move { this.download_icons(&host).await });
        }
    }

    /// Fetches `host`'s manifest, unless that's running already; then its
    /// icons.
    pub fn refresh(self: &Arc<Self>, host: &str) {
        let mut fetching = lock(&self.fetching);
        if fetching.get(host).is_some_and(|f| !f.is_finished()) {
            return;
        }
        let this = self.clone();
        let task_host = host.to_owned();
        let fetch = self
            .handle
            .spawn(async move { this.fetch_manifest(task_host).await });
        fetching.insert(host.to_owned(), fetch);
    }

    async fn fetch_manifest(self: Arc<Self>, host: String) {
        // Before that, the tunnel may not know the host yet.
        self.restored().await;
        let (fetched, source) = match fetch::manifest(&*self.router, &host).await {
            Some(fetched) => {
                lock(&self.refreshed).insert(host.clone());
                (fetched, "fetch")
            }
            // Ours sends no cookies: a manifest behind a login only comes
            // from the page.
            None => match self.reported_manifest(&host) {
                Some(reported) => (reported, "page"),
                None => return,
            },
        };
        let mut changed = false;
        let saved = self.list.update(&host, |app| {
            let mut next = fetched.keeping_files_of(app.manifest.as_ref());
            if source == "page" {
                // Gecko's processed manifest drops display_override.
                next.display_override = app
                    .manifest
                    .iter()
                    .flat_map(|m| m.display_override.clone())
                    .collect();
            }
            changed = app.manifest.as_ref() != Some(&next);
            app.manifest = Some(next);
        });
        match saved {
            Ok(Some((_, after))) => {
                let mode = after
                    .manifest
                    .as_ref()
                    .map_or(Display::Browser, AppManifest::effective_display);
                info!(
                    "MANIFEST host={host} source={source} changed={changed} display={}",
                    mode.value()
                );
            }
            Ok(None) => return,
            Err(e) => {
                warn!("MANIFEST host={host} not saved: {e}");
                return;
            }
        }
        self.download_icons(&host).await;
    }

    /// What a page last reported as `host`'s manifest, if it is one in
    /// Gecko's form ([`AppManifest::from_gecko`]).
    fn reported_manifest(&self, host: &str) -> Option<AppManifest> {
        let reported = lock(&self.reported).get(host)?.clone();
        let json = serde_json::from_str(&reported).ok()?;
        AppManifest::from_gecko(&json, host)
    }

    /// Downloads `host`'s chosen icons that have no file yet (or lost it),
    /// and deletes files no longer used.
    async fn download_icons(&self, host: &str) {
        let Some(dir) = self.list.icon_dir(host) else {
            return;
        };
        let icon_lock = lock(&self.icon_locks)
            .entry(host.to_owned())
            .or_default()
            .clone();
        let _one_at_a_time = icon_lock.lock().await;
        for kind in IconKind::ALL {
            let Some(app) = self.list.find(host) else {
                return;
            };
            let Some(icon) = app.manifest.as_ref().and_then(|m| m.icon(kind)).cloned() else {
                continue;
            };
            if icon.file.as_ref().is_some_and(|f| dir.join(f).is_file()) {
                continue;
            }
            let Some(bytes) = fetch::icon(&*self.router, host, &icon.src).await else {
                continue;
            };
            let (into, src) = (dir.clone(), icon.src.clone());
            let stored =
                tokio::task::spawn_blocking(move || icons::store(&into, kind, &src, &bytes)).await;
            let file = match stored {
                Ok(Ok(Some(file))) => file,
                Ok(Ok(None)) => {
                    warn!(
                        "ICON_REJECTED host={host} kind={} src={}",
                        kind.purpose(),
                        icon.src
                    );
                    continue;
                }
                Ok(Err(e)) => {
                    warn!("ICON_FAILED host={host} kind={}: {e}", kind.purpose());
                    continue;
                }
                Err(e) => {
                    warn!("ICON_FAILED host={host} kind={}: {e}", kind.purpose());
                    continue;
                }
            };
            let saved = self.list.update(host, |app| {
                let current = app.manifest.as_mut().and_then(|m| m.icon_mut(kind));
                if let Some(current) = current
                    && current.src == icon.src
                {
                    current.file = Some(file.clone());
                }
            });
            match saved {
                Ok(Some(_)) => info!(
                    "ICON_SAVED host={host} kind={} file={file} src={}",
                    kind.purpose(),
                    icon.src
                ),
                Ok(None) => {
                    // Removed meanwhile.
                    fs::remove_dir_all(&dir).ok();
                    return;
                }
                Err(e) => warn!("ICON_FAILED host={host}: {e}"),
            }
        }
        let Some(app) = self.list.find(host) else {
            return;
        };
        let manifest = app.manifest.as_ref();
        let keep: Vec<&str> = IconKind::ALL
            .iter()
            .filter_map(|&k| manifest?.icon(k)?.file.as_deref())
            .collect();
        icons::prune(&dir, &keep);
    }

    /// A connection to `host` worked at `ms`: saved with the list within
    /// [`SEEN_SAVE_DELAY`], together with any others by then.
    pub fn seen(self: &Arc<Self>, host: &str, ms: i64) {
        let Some(app) = self.list.find(host) else {
            return;
        };
        {
            let mut pending = lock(&self.unsaved_seen);
            let newer = |t: Option<&i64>| ms > t.copied().unwrap_or(i64::MIN);
            if !newer(app.last_seen_ms.as_ref()) || !newer(pending.get(host)) {
                return;
            }
            pending.insert(host.to_owned(), ms);
        }
        if self.saving_seen.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        self.handle.spawn(async move {
            tokio::time::sleep(SEEN_SAVE_DELAY).await;
            // First, so a time reported meanwhile starts another save.
            this.saving_seen.store(false, Ordering::SeqCst);
            let pending = std::mem::take(&mut *lock(&this.unsaved_seen));
            let saved = this.list.change(|entries| {
                for app in entries {
                    if let Some(&ms) = pending.get(&app.host)
                        && ms > app.last_seen_ms.unwrap_or(i64::MIN)
                    {
                        app.last_seen_ms = Some(ms);
                    }
                }
            });
            match saved {
                Ok(()) => {
                    let mut hosts: Vec<_> = pending.keys().map(String::as_str).collect();
                    hosts.sort_unstable();
                    info!("LAST_SEEN_SAVED {}", hosts.join(","));
                }
                Err(e) => warn!("LAST_SEEN_FAILED: {e}"),
            }
        });
    }

    /// After an update from another source: the saved link names it, so
    /// adding the app again uses it.
    pub fn source_changed(&self, host: &str, link: &AppLink) {
        let link = link.to_string();
        if let Err(e) = self.list.update(host, |app| app.link = link) {
            warn!("saving {host}'s source: {e}");
        }
    }
}

/// Feeds [`Apps::seen`] from the connector's state changes, and counts
/// connected apps as seen every [`SEEN_REFRESH`].
pub(crate) async fn track_seen(apps: Arc<Apps>, connector: Arc<IrohConnector>) {
    let mut events = connector.subscribe();
    let mut refresh = tokio::time::interval(SEEN_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh.tick().await;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok((id, status)) => {
                    if let Some(at) = status.last_connected {
                        apps.seen(&id.host(), epoch_ms(at));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            },
            _ = refresh.tick() => {
                let now = epoch_ms(SystemTime::now());
                for host in connector.hosts() {
                    let status = TargetId::from_host(&host).and_then(|id| connector.status(id));
                    if status.is_some_and(|s| matches!(s.state, CoreState::Connected { .. })) {
                        apps.seen(&host, now);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tunnel_core::host_for;
    use tunnel_core::iroh::SecretKey;

    use super::*;
    use crate::web_manifest::ManifestIcon;

    fn host() -> (String, String) {
        let id = SecretKey::generate().public();
        (host_for(id), id.to_z32())
    }

    fn entry(host: &str, link: &str) -> Entry {
        Entry {
            host: host.into(),
            link: link.into(),
            name: "Notes".into(),
            named: true,
            added_ms: 1,
            manifest: None,
            show_bar: None,
            last_opened_ms: None,
            last_seen_ms: None,
            backends: Vec::new(),
        }
    }

    #[test]
    fn apps_round_trip() {
        let (app, _) = host();
        let (other, _) = host();
        let backend =
            TargetId::backend(id_from_host(&app).unwrap(), SecretKey::generate().public()).host();
        let apps = vec![
            Entry {
                show_bar: Some(false),
                last_opened_ms: Some(2),
                last_seen_ms: Some(3),
                manifest: Some(AppManifest {
                    name: Some("Notes app".into()),
                    start_url: Some(format!("https://{app}/start")),
                    icon: Some(ManifestIcon {
                        src: format!("https://{app}/i.png"),
                        size: Some(192),
                        file: Some("any-1a2b.png".into()),
                    }),
                    ..Default::default()
                }),
                backends: vec![BackendEntry {
                    host: backend,
                    link: "kith://add?ticket=b".into(),
                    name: Some("Home".into()),
                    added_ms: 4,
                }],
                ..entry(&app, "kith://add?ticket=t")
            },
            Entry {
                named: false,
                name: "App x".into(),
                ..entry(&other, "kith://add?app=x&src=https%3A%2F%2Fexample.com%2F")
            },
        ];
        let text = encode(&apps);
        assert_eq!(decode(&text), apps);
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["version"], 3);
    }

    #[test]
    fn bad_entries_lose_only_themselves() {
        let (app, _) = host();
        let id = id_from_host(&app).unwrap();
        let good = TargetId::backend(id, SecretKey::generate().public()).host();
        let elsewhere = TargetId::backend(
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        )
        .host();
        let text = json!({"apps": [
            {"host": app},
            {"host": "../../etc.alt", "link": "l", "name": "n", "added": 1},
            {"host": app, "link": "kith://add?ticket=t", "name": "Notes", "added": 1,
             "manifest": {"startUrl": 7, "name": "M"},
             "backends": [{"host": good}, {"host": elsewhere, "link": "l", "added": 2},
                          {"host": app, "link": "l", "added": 2}, {"host": good, "link": "l", "added": 2}]},
            {"host": app, "link": "again", "name": "Notes", "added": 1},
        ]});
        let apps = decode(&text.to_string());
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].link, "kith://add?ticket=t");
        assert_eq!(
            apps[0].backends.iter().map(|b| &b.host).collect::<Vec<_>>(),
            [&good]
        );
        assert_eq!(
            apps[0].manifest.as_ref().unwrap().name.as_deref(),
            Some("M")
        );
        assert!(decode("not json").is_empty());
        assert!(decode("{}").is_empty());
    }

    #[test]
    fn version_1_names_are_the_users_unless_default() {
        let (app, id) = host();
        let decode_named = |name: &str| {
            let text = json!({"apps": [{"host": app, "link": "l", "added": 1, "name": name}]});
            decode(&text.to_string())[0].named
        };
        assert!(decode_named("Mine"));
        assert!(!decode_named(&default_name(id)));
    }

    #[test]
    fn views() {
        let (app, id) = host();
        let icons = tempfile::tempdir().unwrap();
        let mut saved = Entry {
            named: false,
            name: default_name(id.clone()),
            ..entry(&app, "kith://add?ticket=t")
        };
        let view = saved.view(icons.path());
        assert_eq!(view.endpoint_id, id);
        assert_eq!(view.fingerprint, format!("{}-{}", &id[..4], &id[4..8]));
        assert_eq!(view.label, format!("App {}", view.fingerprint));
        assert_eq!((view.signed, view.local), (false, false));
        assert_eq!((view.display, view.bar_shown), (Display::Browser, true));
        assert_eq!(view.start_url, format!("https://{app}/"));
        assert_eq!(view.icon_path, None);

        // The manifest's names unless the user named it; its display and
        // start; icons once their file is there.
        saved.manifest = Some(AppManifest {
            name: Some("Notes app".into()),
            short_name: Some("Notes".into()),
            display: Some(Display::Standalone),
            start_url: Some(format!("https://{app}/s")),
            icon: Some(ManifestIcon {
                src: format!("https://{app}/i.png"),
                size: None,
                file: Some("any-1.png".into()),
            }),
            ..Default::default()
        });
        let view = saved.view(icons.path());
        assert_eq!(
            (view.label.as_str(), view.short_label.as_str()),
            ("Notes app", "Notes")
        );
        assert_eq!((view.display, view.bar_shown), (Display::Standalone, false));
        assert_eq!(view.start_url, format!("https://{app}/s"));
        assert_eq!(view.icon_path, None);
        fs::create_dir_all(icons.path().join(&app)).unwrap();
        fs::write(icons.path().join(&app).join("any-1.png"), b"png").unwrap();
        let path = saved.view(icons.path()).icon_path.unwrap();
        assert!(path.ends_with(&format!("{app}/any-1.png")), "{path}");
        saved.named = true;
        saved.show_bar = Some(true);
        let view = saved.view(icons.path());
        assert_eq!(
            (view.label, view.short_label),
            (saved.name.clone(), saved.name.clone())
        );
        assert!(view.bar_shown);

        let signed = entry(
            &app,
            &format!("kith://add?app={id}&src=https%3A%2F%2Fexample.com%2F"),
        );
        let local = entry(&app, &format!("kith://add?app={id}"));
        assert_eq!(
            [&signed, &local].map(|e| {
                let v = e.view(icons.path());
                (v.signed, v.local)
            }),
            [(true, false), (true, true)]
        );
        let backend = BackendEntry {
            host: "5a776caca08fxyz.x.alt".into(),
            link: "l".into(),
            name: None,
            added_ms: 1,
        };
        assert_eq!(backend.view().label, "Server 5a77-6cac");
    }

    #[test]
    fn the_list_is_saved_and_published() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _) = host();
        let list = AppList::open(Some(dir.path()), dir.path());
        assert!(list.entries().is_empty());
        let mut views = list.subscribe();
        list.change(|e| e.push(entry(&app, "l"))).unwrap();
        assert!(views.has_changed().unwrap());
        assert_eq!(views.borrow_and_update()[0].host, app);
        // No change, nothing published or written.
        list.update(&app, |e| e.named = true).unwrap();
        assert!(!views.has_changed().unwrap());
        assert_eq!(list.update("x.alt", |_| {}).unwrap(), None);

        let (before, after) = list
            .update(&app, |e| e.show_bar = Some(true))
            .unwrap()
            .unwrap();
        assert_eq!((before.show_bar, after.show_bar), (None, Some(true)));
        let again = AppList::open(Some(dir.path()), dir.path());
        assert_eq!(again.entries(), list.entries());
        assert_eq!(
            load_apps(dir.path().to_string_lossy().into_owned()),
            *list.views()
        );
        assert_eq!(
            list.icon_dir(&app).unwrap(),
            dir.path().join("icons").join(&app)
        );
        assert_eq!(list.icon_dir("../x.alt"), None);
    }
}
