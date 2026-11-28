//! `kith sign`, `kith bundle` and `kith manifest show`: making, packing
//! and checking a signed app's `kith.manifest` (see
//! docs/apps-and-backends.md).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use kith_server::load_or_create_secret_key;
use tunnel_core::bundle::{self, BUNDLE_EXTENSION, Bundle};
use tunnel_core::host_for;
use tunnel_core::kith_proto::{AppLink, FileEntry, MANIFEST_FILE, Manifest, SignedManifest};
use tunnel_core::signed::fetch_manifest;

pub struct Sign {
    pub dir: PathBuf,
    pub key: PathBuf,
    pub version: Option<u64>,
    pub fallback: Option<String>,
    pub src: Option<String>,
}

/// Hashes every file under `dir`, and writes `dir/kith.manifest` signed
/// with the key in `key` (created if missing). Prints one JSON line.
pub fn sign(args: Sign) -> anyhow::Result<()> {
    let existed = args.key.exists();
    let key = load_or_create_secret_key(&args.key)
        .with_context(|| format!("key {}", args.key.display()))?;
    if !existed {
        eprintln!(
            "Created a new publisher key in {}. It is the app's identity: keep it secret and back \
             it up. Losing it means a new app, with none of the old one's data.",
            args.key.display()
        );
    }

    let mut files = BTreeMap::new();
    collect(&args.dir, &args.dir, &mut files)?;
    anyhow::ensure!(!files.is_empty(), "no files in {}", args.dir.display());
    let out = args.dir.join(MANIFEST_FILE);
    let previous = fs::read(&out)
        .ok()
        .and_then(|raw| SignedManifest::verify(&raw, Some(key.public())).ok())
        .map(|m| m.version());
    let version = match args.version {
        Some(v) => v,
        // Seconds since the epoch: increasing with every build, without
        // keeping state anywhere.
        None => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("clock before 1970")?
            .as_secs()
            .max(previous.map_or(0, |p| p + 1)),
    };
    if let Some(previous) = previous
        && version <= previous
    {
        eprintln!(
            "Warning: version {version} isn't higher than the {previous} already in {}; phones \
             that have it won't update.",
            out.display()
        );
    }
    let count = files.len();
    let signed = SignedManifest::sign(
        &key,
        Manifest {
            version,
            fallback: args.fallback,
            files,
        },
    )?;
    fs::write(&out, signed.as_bytes()).with_context(|| format!("writing {}", out.display()))?;

    let id = key.public();
    let link = args
        .src
        .map(|src| AppLink::new(id, &src).map(|l| l.to_string()))
        .transpose()?;
    println!(
        "{}",
        serde_json::json!({
            "app": id.to_z32(),
            "host": host_for(id),
            "version": version,
            "files": count,
            "manifest": out,
            "link": link,
        })
    );
    Ok(())
}

/// Every file under `dir`, by its path from `root` (`/` first). Symlinks
/// are followed; `kith.manifest` at the root is skipped.
fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<String, FileEntry>) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        let meta = fs::metadata(&path).with_context(|| format!("{}", path.display()))?;
        if meta.is_dir() {
            collect(root, &path, files)?;
            continue;
        }
        let relative = path.strip_prefix(root).expect("under root");
        let name = relative
            .components()
            .map(|c| {
                c.as_os_str()
                    .to_str()
                    .with_context(|| format!("{}: not UTF-8", path.display()))
            })
            .collect::<anyhow::Result<Vec<_>>>()?
            .join("/");
        if name == MANIFEST_FILE {
            continue;
        }
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        files.insert(format!("/{name}"), FileEntry::of(&bytes));
    }
    Ok(())
}

/// Writes the bundle of the signed app in `dir` to `out`. Prints one JSON
/// line.
pub fn bundle(dir: &Path, out: &Path) -> anyhow::Result<()> {
    if out.extension().is_none_or(|e| e != BUNDLE_EXTENSION) {
        eprintln!(
            "Warning: {} doesn't end in .{BUNDLE_EXTENSION}",
            out.display()
        );
    }
    let manifest = bundle::write(dir, out)?;
    let id = manifest.publisher();
    println!(
        "{}",
        serde_json::json!({
            "app": id.to_z32(),
            "host": host_for(id),
            "version": manifest.version(),
            "files": manifest.manifest().files.len(),
            "bundle": out,
            "bytes": fs::metadata(out)?.len(),
        })
    );
    Ok(())
}

/// Verifies the manifest at `source` (a file, a directory holding one, a
/// `.kith` bundle, or a source's base URL) and prints it. A bundle's files
/// are checked too.
pub async fn show(source: &str, list: bool) -> anyhow::Result<()> {
    let manifest = if source.starts_with("https://") || source.starts_with("http://") {
        // Any URL: the checks on an add link's source are for phones.
        let mut url = url::Url::parse(source)?;
        if url.path().ends_with(&format!("/{MANIFEST_FILE}")) {
            url = url.join(".")?;
        } else if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        fetch_manifest(&url).await?
    } else if Path::new(source)
        .extension()
        .is_some_and(|e| e == BUNDLE_EXTENSION)
    {
        let mut bundle = Bundle::open(Path::new(source))?;
        bundle.verify()?;
        bundle.manifest().clone()
    } else {
        let mut path = PathBuf::from(source);
        if path.is_dir() {
            path.push(MANIFEST_FILE);
        }
        let raw = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        SignedManifest::verify(&raw, None)?
    };
    let id = manifest.publisher();
    let body = manifest.manifest();
    println!("signed by  {} ({})", id.to_z32(), host_for(id));
    println!("version    {}", body.version);
    if let Some(fallback) = &body.fallback {
        println!("fallback   {fallback}");
    }
    println!("files      {}", body.files.len());
    if list {
        for (path, file) in &body.files {
            println!("  {}  {path}", file.hex());
        }
    }
    Ok(())
}
