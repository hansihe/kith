//! The default store: one JSON file.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use iroh::EndpointId;
use kith_proto::PairError;

use crate::store::{ClientRecord, InviteRecord, State, Store, UnixTime};

/// Keeps the allowed list and invites in one JSON file.
///
/// Every operation takes an exclusive lock (on a sibling `<file>.lock`),
/// reads the file, and for changes writes a temporary file and renames it
/// over the original. So several processes can share the file: e.g.
/// `tunnel serve invite` adds an invite while `tunnel serve` runs, and
/// redeeming stays atomic across them. The cost is a file read per
/// operation, which is fine at the rate phones connect.
///
/// On unix the file is readable only by its owner.
#[derive(Debug, Clone)]
pub struct FileStore {
    inner: Arc<Paths>,
}

#[derive(Debug)]
struct Paths {
    file: PathBuf,
    lock: PathBuf,
    tmp: PathBuf,
}

impl FileStore {
    /// Opens the store at `path`, creating it (and its parent directories)
    /// if needed.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let file = path.into();
        let sibling = |ext: &str| {
            let mut name = OsString::from(file.as_os_str());
            name.push(ext);
            PathBuf::from(name)
        };
        let store = Self {
            inner: Arc::new(Paths {
                lock: sibling(".lock"),
                tmp: sibling(".tmp"),
                file,
            }),
        };
        if let Some(dir) = store.inner.file.parent() {
            crate::key::create_private_dir(dir)?;
        }
        // Creates the file, and checks early that an existing one parses.
        store.inner.transact(|_| true)?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.inner.file
    }

    /// Runs `f` on the locked state in a blocking task. `f` returns its
    /// result and whether it changed the state.
    async fn run<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State) -> (R, bool) + Send + 'static,
    ) -> anyhow::Result<R> {
        let inner = self.inner.clone();
        let result = tokio::task::spawn_blocking(move || {
            let mut out = None;
            inner.transact(|state| {
                let (r, changed) = f(state);
                out = Some(r);
                changed
            })?;
            Ok::<_, io::Error>(out.expect("transact runs f"))
        })
        .await
        .context("store task failed")?;
        result.with_context(|| format!("store {}", self.inner.file.display()))
    }

    async fn read<R: Send + 'static>(
        &self,
        f: impl FnOnce(&State) -> R + Send + 'static,
    ) -> anyhow::Result<R> {
        self.run(|state| (f(state), false)).await
    }

    async fn write<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut State) -> R + Send + 'static,
    ) -> anyhow::Result<R> {
        self.run(|state| (f(state), true)).await
    }
}

impl Paths {
    /// Locked read-modify-write. `f` returns whether to write back.
    fn transact(&self, f: impl FnOnce(&mut State) -> bool) -> io::Result<()> {
        let lock = private_file_options().write(true).open(&self.lock)?;
        // Blocks until other processes (or other FileStores on this file)
        // are done; released when `lock` is dropped.
        lock.lock()?;

        let (mut state, exists) = match fs::read(&self.file) {
            Ok(bytes) => (serde_json::from_slice(&bytes).map_err(invalid_data)?, true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (State::default(), false),
            Err(e) => return Err(e),
        };
        if f(&mut state) || !exists {
            self.replace(&state)?;
        }
        Ok(())
    }

    /// Writes a temporary file and renames it over the real one, so a crash
    /// leaves either the old or the new state, never half of one.
    fn replace(&self, state: &State) -> io::Result<()> {
        let mut json = serde_json::to_vec_pretty(state).map_err(invalid_data)?;
        json.push(b'\n');
        let mut tmp = private_file_options()
            .write(true)
            .truncate(true)
            .open(&self.tmp)?;
        tmp.write_all(&json)?;
        tmp.sync_all()?;
        drop(tmp);
        fs::rename(&self.tmp, &self.file)?;
        if let Some(dir) = self.file.parent().filter(|d| !d.as_os_str().is_empty()) {
            // Persist the rename itself. Not possible on every platform.
            File::open(dir).and_then(|d| d.sync_all()).ok();
        }
        Ok(())
    }
}

/// Create-if-missing, owner-only on unix.
pub(crate) fn private_file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

fn invalid_data(e: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

#[async_trait]
impl Store for FileStore {
    async fn is_allowed(&self, id: EndpointId) -> anyhow::Result<bool> {
        self.read(move |s| s.is_allowed(id)).await
    }

    async fn record_seen(&self, id: EndpointId, at: UnixTime) -> anyhow::Result<()> {
        self.run(move |s| {
            let known = s.is_allowed(id);
            s.record_seen(id, at);
            ((), known)
        })
        .await
    }

    async fn create_invite(&self, invite: InviteRecord) -> anyhow::Result<()> {
        self.write(move |s| s.create_invite(invite)).await
    }

    async fn redeem_invite(
        &self,
        token_hash: [u8; 32],
        client: EndpointId,
        now: UnixTime,
    ) -> anyhow::Result<Result<ClientRecord, PairError>> {
        self.run(move |s| {
            let pruned = s.prune_invites(now);
            let result = s.redeem_invite(token_hash, client, now);
            let changed = pruned || result.is_ok();
            (result, changed)
        })
        .await
    }

    async fn list_clients(&self) -> anyhow::Result<Vec<ClientRecord>> {
        self.read(|s| s.clients.clone()).await
    }

    async fn remove_client(&self, id: EndpointId) -> anyhow::Result<bool> {
        self.run(move |s| {
            let removed = s.remove_client(id);
            (removed, removed)
        })
        .await
    }

    async fn list_invites(&self) -> anyhow::Result<Vec<InviteRecord>> {
        self.read(|s| s.invites.clone()).await
    }

    async fn revoke_invite(&self, token_hash: [u8; 32]) -> anyhow::Result<bool> {
        self.run(move |s| {
            let removed = s.revoke_invite(token_hash);
            (removed, removed)
        })
        .await
    }
}
