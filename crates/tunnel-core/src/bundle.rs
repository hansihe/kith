//! `.kith` bundles: a signed app in one file, installed from the phone's
//! storage instead of fetched from a source (see
//! docs/apps-and-backends.md).
//!
//! A bundle is a zip archive with the app's `kith.manifest` at its root and
//! every file the manifest lists at its path, without the leading `/`
//! (`/assets/app.js` is the entry `assets/app.js`). Entries the manifest
//! doesn't list are ignored. Files are only ever looked up by the paths the
//! signed manifest lists and stored by their hash, so an entry's name can't
//! point anywhere else.
//!
//! [`write`] makes one from a signed directory (`kith bundle`); reading
//! one is [`Bundle::open`], and installing it
//! [`SignedApps::add_bundle`](crate::SignedApps::add_bundle).

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use kith_proto::{FileEntry, MANIFEST_FILE, MAX_MANIFEST_LEN, SignedManifest};
use sha2::{Digest, Sha256};
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::signed::{MAX_FILE_LEN, SignedAppError};

/// The file extension of bundles.
pub const BUNDLE_EXTENSION: &str = "kith";

/// An opened bundle whose manifest is verified. Its files are checked
/// against the manifest's hashes as they are extracted.
pub struct Bundle {
    path: PathBuf,
    archive: ZipArchive<fs::File>,
    manifest: SignedManifest,
}

impl Bundle {
    /// Opens the bundle at `path` and verifies its `kith.manifest`, by
    /// whichever key signed it.
    pub fn open(path: &Path) -> Result<Self, SignedAppError> {
        let bad = |error: String| SignedAppError::Bundle {
            path: path.display().to_string(),
            error,
        };
        let file = fs::File::open(path)?;
        let mut archive = ZipArchive::new(file).map_err(|e| bad(format!("not a zip file: {e}")))?;
        let mut raw = Vec::new();
        {
            let entry = archive.by_name(MANIFEST_FILE).map_err(|e| match e {
                ZipError::FileNotFound => bad(format!("no {MANIFEST_FILE}")),
                e => bad(format!("{MANIFEST_FILE}: {e}")),
            })?;
            entry
                .take(MAX_MANIFEST_LEN as u64 + 1)
                .read_to_end(&mut raw)
                .map_err(|e| bad(format!("{MANIFEST_FILE}: {e}")))?;
        }
        let manifest =
            SignedManifest::verify(&raw, None).map_err(|error| SignedAppError::Manifest {
                from: path.display().to_string(),
                error,
            })?;
        Ok(Self {
            path: path.to_owned(),
            archive,
            manifest,
        })
    }

    pub fn manifest(&self) -> &SignedManifest {
        &self.manifest
    }

    /// Extracts every file the manifest lists that isn't in `files` yet
    /// into `files/<sha256 hex>`, each written to a temporary file and
    /// renamed into place only if its hash matches. Blocking.
    pub(crate) fn extract(&mut self, files: &Path) -> Result<(), SignedAppError> {
        fs::create_dir_all(files)?;
        for (path, file) in self.listed() {
            let dest = files.join(file.hex());
            if dest.exists() {
                continue;
            }
            let tmp = files.join(format!("{}.{:016x}.tmp", file.hex(), rand::random::<u64>()));
            let result = (|| -> Result<(), SignedAppError> {
                let mut out = fs::File::create(&tmp)?;
                self.read(&path, file, |chunk| out.write_all(chunk))?;
                out.sync_all()?;
                fs::rename(&tmp, &dest)?;
                Ok(())
            })();
            if result.is_err() {
                fs::remove_file(&tmp).ok();
            }
            result?;
        }
        Ok(())
    }

    /// Checks that the bundle has every file the manifest lists, with the
    /// right hash. Blocking.
    pub fn verify(&mut self) -> Result<(), SignedAppError> {
        for (path, file) in self.listed() {
            self.read(&path, file, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Each file the manifest lists once (by hash), with a path to it.
    fn listed(&self) -> Vec<(String, FileEntry)> {
        let mut seen = HashSet::new();
        self.manifest
            .manifest()
            .files
            .iter()
            .filter(|(_, file)| seen.insert(**file))
            .map(|(path, file)| (path.clone(), *file))
            .collect()
    }

    /// Reads the entry for `path` into `sink`, failing if it is missing,
    /// too large or not `file`.
    fn read(
        &mut self,
        path: &str,
        file: FileEntry,
        mut sink: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> Result<(), SignedAppError> {
        let bad = |error: String| SignedAppError::Bundle {
            path: self.path.display().to_string(),
            error,
        };
        let mut entry = match self.archive.by_name(path.trim_start_matches('/')) {
            Ok(entry) if !entry.is_dir() => entry,
            Ok(_) | Err(ZipError::FileNotFound) => return Err(bad(format!("no {path}"))),
            Err(e) => return Err(bad(format!("{path}: {e}"))),
        };
        let too_large = || SignedAppError::TooLarge {
            path: path.to_owned(),
        };
        if entry.size() > MAX_FILE_LEN {
            return Err(too_large());
        }
        let mut hash = Sha256::new();
        let mut len = 0u64;
        let mut buf = vec![0; 64 * 1024];
        loop {
            // Reading checks the entry's CRC at the end, too.
            let n = match entry.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(bad(format!("{path}: {e}"))),
            };
            len += n as u64;
            if len > MAX_FILE_LEN {
                return Err(too_large());
            }
            hash.update(&buf[..n]);
            sink(&buf[..n])?;
        }
        if <[u8; 32]>::from(hash.finalize()) != file.sha256 {
            return Err(SignedAppError::Hash {
                path: path.to_owned(),
            });
        }
        Ok(())
    }
}

/// Writes a bundle of the signed app in `dir` (its `kith.manifest` and
/// every file it lists, each checked against its hash) to `out`, and
/// returns the manifest. The same directory always makes the same bytes:
/// entries are in the manifest's order, with no timestamps.
pub fn write(dir: &Path, out: &Path) -> Result<SignedManifest, BundleWriteError> {
    let raw = fs::read(dir.join(MANIFEST_FILE))
        .map_err(|e| BundleWriteError::Io(format!("{}", dir.join(MANIFEST_FILE).display()), e))?;
    let manifest = SignedManifest::verify(&raw, None)?;
    // Inside `dir`, the next `kith sign` would list the bundle itself.
    if let (Ok(dir), Some(parent)) = (dir.canonicalize(), out.parent())
        && let Ok(parent) = (if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        })
        .canonicalize()
        && parent.starts_with(&dir)
    {
        return Err(BundleWriteError::InsideApp);
    }

    let tmp = out.with_extension(format!("{:016x}.tmp", rand::random::<u64>()));
    let result = (|| {
        let io_err = |what: &Path| {
            let what = what.display().to_string();
            move |e| BundleWriteError::Io(what, e)
        };
        let mut zip = ZipWriter::new(fs::File::create(&tmp).map_err(io_err(&tmp))?);
        let options = |path: &str| {
            SimpleFileOptions::default()
                .last_modified_time(DateTime::default())
                .unix_permissions(0o644)
                .compression_method(if is_compressed(path) {
                    CompressionMethod::Stored
                } else {
                    CompressionMethod::Deflated
                })
        };
        zip.start_file(MANIFEST_FILE, options(MANIFEST_FILE))?;
        zip.write_all(&raw).map_err(io_err(&tmp))?;
        for (path, file) in &manifest.manifest().files {
            let source = dir.join(path.trim_start_matches('/'));
            let bytes = fs::read(&source).map_err(io_err(&source))?;
            if FileEntry::of(&bytes) != *file {
                return Err(BundleWriteError::Changed(path.clone()));
            }
            zip.start_file(path.trim_start_matches('/'), options(path))?;
            zip.write_all(&bytes).map_err(io_err(&tmp))?;
        }
        zip.finish()?.sync_all().map_err(io_err(&tmp))?;
        fs::rename(&tmp, out).map_err(io_err(out))
    })();
    if result.is_err() {
        fs::remove_file(&tmp).ok();
    }
    result.map(|()| manifest)
}

/// Why [`write`] failed.
#[derive(Debug, thiserror::Error)]
pub enum BundleWriteError {
    #[error("{0}: {1}")]
    Io(String, #[source] io::Error),
    #[error("{MANIFEST_FILE}: {0}")]
    Manifest(#[from] kith_proto::ManifestError),
    #[error("{0} changed since it was signed: sign the directory again")]
    Changed(String),
    #[error("the bundle must be written outside the app's directory")]
    InsideApp,
    #[error("zip: {0}")]
    Zip(#[from] ZipError),
}

/// Formats that compressing again wouldn't make smaller.
fn is_compressed(path: &str) -> bool {
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "woff"
            | "woff2"
            | "mp3"
            | "ogg"
            | "oga"
            | "mp4"
            | "webm"
            | "gz"
            | "br"
            | "zst"
            | "zip"
    )
}
