//! Direct addresses this phone last reached each server on, kept across
//! restarts.
//!
//! Links carry only a server's id and relay URL, so a phone that starts
//! fresh (app restart, or its endpoint closed when idle) dials through the
//! relay and only moves to a direct path once hole-punching succeeds: about
//! 450 ms instead of 15 ms on a LAN. So the connector remembers the direct
//! addresses each connection ended up using and hands them to the next dial
//! as hints, next to the relay. They are local knowledge: never put in a
//! link, and dropped when the server is removed.
//!
//! One small text file, one line per server, most recent address first:
//!
//! ```text
//! <z-base-32 endpoint id> 192.168.1.20:41641 [2001:db8::20]:41641
//! ```

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use iroh::EndpointId;
use tracing::{debug, warn};

use crate::iroh_connector::lock;

/// How many addresses are kept per server. A server rarely has more than a
/// LAN, a VPN and an IPv6 address that work; older ones drop off the end.
pub const MAX_REMEMBERED_ADDRS: usize = 4;

/// The file's name in the storage directory.
pub const FILE_NAME: &str = "direct-addrs";

/// Remembered direct addresses per server, in memory and (with a storage
/// directory) on disk.
#[derive(Debug, Default)]
pub(crate) struct AddrBook {
    /// `None`: in memory only.
    path: Option<PathBuf>,
    entries: Mutex<HashMap<EndpointId, Vec<SocketAddr>>>,
    /// Held while writing, so writes land in order.
    writing: Mutex<()>,
}

impl AddrBook {
    /// Loads the book from `dir` (created if missing). A missing file is an
    /// empty book; lines that don't parse are skipped.
    pub fn load(dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let path = dir.join(FILE_NAME);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut entries = HashMap::new();
        for line in text.lines() {
            let mut fields = line.split_ascii_whitespace();
            let Some(Ok(id)) = fields.next().map(EndpointId::from_z32) else {
                continue;
            };
            let addrs: Vec<SocketAddr> = fields
                .filter_map(|a| a.parse().ok())
                .take(MAX_REMEMBERED_ADDRS)
                .collect();
            if !addrs.is_empty() {
                entries.insert(id, addrs);
            }
        }
        debug!(path = %path.display(), servers = entries.len(), "loaded direct addresses");
        Ok(Self {
            path: Some(path),
            entries: Mutex::new(entries),
            writing: Mutex::default(),
        })
    }

    /// The addresses remembered for `id`, most recent first.
    pub fn get(&self, id: EndpointId) -> Vec<SocketAddr> {
        lock(&self.entries).get(&id).cloned().unwrap_or_default()
    }

    /// Puts `addrs` (most preferred first) in front of what is remembered
    /// for `id`, keeping at most [`MAX_REMEMBERED_ADDRS`]. Writes the file
    /// if that changed anything.
    pub fn remember(&self, id: EndpointId, addrs: impl IntoIterator<Item = SocketAddr>) {
        let changed = {
            let mut entries = lock(&self.entries);
            let old = entries.get(&id).cloned().unwrap_or_default();
            let mut new: Vec<SocketAddr> = Vec::with_capacity(MAX_REMEMBERED_ADDRS);
            for addr in addrs.into_iter().chain(old.iter().copied()) {
                if new.len() < MAX_REMEMBERED_ADDRS && !new.contains(&addr) {
                    new.push(addr);
                }
            }
            let changed = new != old;
            if changed {
                debug!(remote = %id.fmt_short(), addrs = ?new, "remembering direct addresses");
                entries.insert(id, new);
            }
            changed
        };
        if changed {
            self.save();
        }
    }

    /// Drops what is remembered for `id`.
    pub fn forget(&self, id: EndpointId) {
        if lock(&self.entries).remove(&id).is_some() {
            self.save();
        }
    }

    /// Writes the whole book (it is small) to a temporary file and renames
    /// it over the old one, so a crash never leaves half a file. Failures
    /// are logged: the book is only an optimisation.
    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let _writing = lock(&self.writing);
        // Taken after `writing`, so the last write has the latest entries.
        let text: String = lock(&self.entries)
            .iter()
            .map(|(id, addrs)| {
                let addrs: Vec<String> = addrs.iter().map(SocketAddr::to_string).collect();
                format!("{} {}\n", id.to_z32(), addrs.join(" "))
            })
            .collect();
        let tmp = path.with_extension("tmp");
        let result = (|| {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if let Err(e) = result {
            warn!(path = %path.display(), "could not save direct addresses: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use iroh::SecretKey;

    use super::*;

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn remembers_most_recent_first_and_persists() {
        let dir = std::env::temp_dir().join(format!("addr-book-{}", rand::random::<u64>()));
        let (a, b) = (
            SecretKey::generate().public(),
            SecretKey::generate().public(),
        );
        let book = AddrBook::load(&dir).unwrap();
        assert!(book.get(a).is_empty());

        book.remember(a, [addr("192.168.1.2:1000")]);
        book.remember(a, [addr("[2001:db8::2]:1000"), addr("192.168.1.2:1000")]);
        book.remember(b, [addr("10.0.0.1:5")]);
        for i in 0..5 {
            book.remember(b, [SocketAddr::from(([10, 0, 1, i], 5))]);
        }
        assert_eq!(
            book.get(a),
            [addr("[2001:db8::2]:1000"), addr("192.168.1.2:1000")]
        );
        assert_eq!(book.get(b).len(), MAX_REMEMBERED_ADDRS);
        assert_eq!(book.get(b)[0], addr("10.0.1.4:5"));

        let again = AddrBook::load(&dir).unwrap();
        assert_eq!(again.get(a), book.get(a));
        assert_eq!(again.get(b), book.get(b));

        again.forget(a);
        assert!(AddrBook::load(&dir).unwrap().get(a).is_empty());

        // Garbage is skipped, not fatal.
        fs::write(dir.join(FILE_NAME), "nonsense\nxyz 1.2.3.4:5\n").unwrap();
        assert!(AddrBook::load(&dir).unwrap().get(b).is_empty());
        fs::remove_dir_all(&dir).ok();
    }
}
