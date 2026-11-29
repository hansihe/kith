//! `kith sign`, `kith bundle` and `kith manifest show`: making, packing
//! and checking a signed app's `kith.manifest` (see
//! docs/design.md, "Publishing").

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use kith_server::iroh::SecretKey;
use kith_server::load_or_create_secret_key;
use tunnel_core::bundle::{self, BUNDLE_EXTENSION, Bundle};
use tunnel_core::iroh::Endpoint;
use tunnel_core::iroh::endpoint::presets;
use tunnel_core::kith_proto::{AppLink, FileEntry, MANIFEST_FILE, Manifest, SignedManifest};
use tunnel_core::signed::fetch_manifest;
use tunnel_core::{ShareClient, host_for};

pub struct Sign {
    pub dir: PathBuf,
    pub key: Option<PathBuf>,
    /// Create `key` (refused if it exists).
    pub new_key: bool,
    pub version: Option<u64>,
    pub fallback: Option<String>,
    pub src: Option<String>,
    pub bundle: Option<String>,
}

/// Where `kith sign` takes the key from without `--key`.
pub const KEY_ENV: &str = "KITH_PUBLISHER_KEY";

/// Hashes every file under `dir` (see [`collect`]), and writes
/// `dir/kith.manifest` signed with the key in `key` (created with
/// `new_key`) or [`KEY_ENV`]. Prints one JSON line.
pub fn sign(args: Sign) -> anyhow::Result<()> {
    let root = fs::canonicalize(&args.dir).with_context(|| format!("{}", args.dir.display()))?;
    let key = match &args.key {
        Some(path) => {
            // Signed into the app, the key would ship with it.
            if let Some(parent) = path.parent().and_then(|p| {
                fs::canonicalize(if p.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    p
                })
                .ok()
            }) && parent.starts_with(&root)
            {
                anyhow::bail!(
                    "the key {} is inside {}: it would be published with the app. Keep it \
                     elsewhere.",
                    path.display(),
                    args.dir.display()
                );
            }
            match (path.exists(), args.new_key) {
                (true, true) => anyhow::bail!(
                    "{} exists: --new-key makes a new key (a new app), and won't replace one",
                    path.display()
                ),
                (false, false) => anyhow::bail!(
                    "no key file {}. To make a new publisher key, which is a new app, add \
                     --new-key.",
                    path.display()
                ),
                _ => {}
            }
            let key = load_or_create_secret_key(path)
                .with_context(|| format!("key {}", path.display()))?;
            if args.new_key {
                eprintln!(
                    "Created a new publisher key in {}. It is the app's identity: keep it secret \
                     and back it up. Losing it means a new app, with none of the old one's data.",
                    path.display()
                );
            }
            key
        }
        None => std::env::var(KEY_ENV)
            .map_err(|_| anyhow::anyhow!("no --key, and {KEY_ENV} isn't set"))?
            .trim()
            .parse::<SecretKey>()
            .map_err(|e| anyhow::anyhow!("{KEY_ENV}: not a secret key: {e}"))?,
    };
    // Checked as an add link's src, and written as the link would have it.
    let src = args
        .src
        .as_deref()
        .map(|src| AppLink::new(key.public(), src))
        .transpose()?;

    let out = args.dir.join(MANIFEST_FILE);
    // One signed by another key: signing over it would start a new app.
    let previous = match fs::read(&out)
        .ok()
        .map(|raw| SignedManifest::verify(&raw, None))
    {
        Some(Ok(m)) if m.publisher() != key.public() => anyhow::bail!(
            "{} is signed by another key (app {}), not this one (app {}). A new key is a new \
             app; delete the manifest to sign the files as one anyway.",
            out.display(),
            m.publisher().to_z32(),
            key.public().to_z32()
        ),
        Some(Ok(m)) => Some(m.version()),
        _ => None,
    };
    let mut files = BTreeMap::new();
    let mut hidden = Vec::new();
    collect(&root, &root, &mut files, &mut hidden)?;
    if !hidden.is_empty() {
        eprintln!("Left out hidden files: {}", hidden.join(", "));
    }
    anyhow::ensure!(!files.is_empty(), "no files in {}", args.dir.display());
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
            source: src
                .as_ref()
                .and_then(|l| l.src.as_ref())
                .map(|u| u.to_string()),
            bundle: args.bundle.clone(),
            files,
        },
    )?;
    fs::write(&out, signed.as_bytes()).with_context(|| format!("writing {}", out.display()))?;

    let id = key.public();
    let link = src.map(|l| l.to_string());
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

/// Every file under `dir`, by its path from `root` (canonical; `/`
/// first). `kith.manifest` at the root is skipped, and so are hidden files
/// and directories (`.git`, `.env`; added to `hidden`) other than
/// `.well-known`. Symlinks are followed if they point inside `root`.
pub(crate) fn collect(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, FileEntry>,
    hidden: &mut Vec<String>,
) -> anyhow::Result<()> {
    let mut entries = fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    entries.sort();
    for path in entries {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with('.') && n != ".well-known")
        {
            let relative = path.strip_prefix(root).expect("under root");
            hidden.push(relative.display().to_string());
            continue;
        }
        let target = fs::canonicalize(&path).with_context(|| format!("{}", path.display()))?;
        anyhow::ensure!(
            target.starts_with(root),
            "{} links to {}, outside the app's directory",
            path.display(),
            target.display()
        );
        let meta = fs::metadata(&target).with_context(|| format!("{}", path.display()))?;
        if meta.is_dir() {
            collect(root, &path, files, hidden)?;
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
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned());
    if let Some(declared) = &manifest.manifest().bundle
        && name.as_ref() != Some(declared)
    {
        eprintln!(
            "Warning: the manifest says the source has the bundle as {declared}; upload {} under \
             that name.",
            out.display()
        );
    }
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
/// `.kith` bundle, a source's base URL, or an app's link) and prints it. A
/// bundle's files are checked too.
pub async fn show(source: &str, list: bool) -> anyhow::Result<()> {
    let manifest = if source
        .get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("kith:"))
    {
        let link: AppLink = source.parse()?;
        if let Some(secret) = link.share {
            let endpoint = Endpoint::builder(presets::N0)
                .bind()
                .await
                .context("binding iroh endpoint")?;
            let manifest = async {
                ShareClient::connect(&endpoint, link.publisher, secret)
                    .await?
                    .manifest()
                    .await
            }
            .await;
            endpoint.close().await;
            manifest?
        } else if let Some(src) = &link.src {
            let manifest = fetch_manifest(src).await?;
            anyhow::ensure!(
                manifest.publisher() == link.publisher,
                "{src} has app {}'s manifest, not the link's",
                manifest.publisher().to_z32()
            );
            manifest
        } else {
            anyhow::bail!("the link has no source (src or share) to fetch from");
        }
    } else if source.starts_with("https://") || source.starts_with("http://") {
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
    if let Some(source) = &body.source {
        println!("source     {source}");
    }
    if let Some(bundle) = &body.bundle {
        println!("bundle     {bundle}");
    }
    println!("files      {}", body.files.len());
    if list {
        for (path, file) in &body.files {
            println!("  {}  {path}", file.hex());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(dir: &Path, key: &Path, new_key: bool) -> Sign {
        Sign {
            dir: dir.to_owned(),
            key: Some(key.to_owned()),
            new_key,
            version: Some(1),
            fallback: None,
            src: None,
            bundle: None,
        }
    }

    fn signed(dir: &Path) -> Manifest {
        let raw = fs::read(dir.join(MANIFEST_FILE)).unwrap();
        SignedManifest::verify(&raw, None)
            .unwrap()
            .manifest()
            .clone()
    }

    #[test]
    fn keys_are_made_only_when_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dist");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("index.html"), "<p>hi").unwrap();
        let key = tmp.path().join("app.key");

        // A missing key file is a typo until --new-key says otherwise.
        let err = sign(args(&dir, &key, false)).unwrap_err().to_string();
        assert!(err.contains("--new-key"), "{err}");
        assert!(!key.exists());
        sign(args(&dir, &key, true)).unwrap();
        assert!(key.exists());
        let err = sign(args(&dir, &key, true)).unwrap_err().to_string();
        assert!(err.contains("exists"), "{err}");
        sign(args(&dir, &key, false)).unwrap();

        // Another key over this manifest would be a new app.
        let other = tmp.path().join("other.key");
        let err = sign(args(&dir, &other, true)).unwrap_err().to_string();
        assert!(err.contains("signed by another key"), "{err}");

        // A key in the directory would be published.
        let inside = dir.join("app.key");
        let err = sign(args(&dir, &inside, true)).unwrap_err().to_string();
        assert!(err.contains("inside"), "{err}");
        assert!(!inside.exists());
    }

    #[test]
    #[cfg(unix)]
    fn hidden_files_and_outside_links_stay_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dist");
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(dir.join(".well-known")).unwrap();
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::write(dir.join("index.html"), "<p>hi").unwrap();
        fs::write(dir.join(".env"), "SECRET=1").unwrap();
        fs::write(dir.join(".git/HEAD"), "ref").unwrap();
        fs::write(dir.join(".well-known/security.txt"), "x").unwrap();
        fs::write(dir.join("a/app.js"), "1").unwrap();
        std::os::unix::fs::symlink(dir.join("a"), dir.join("b")).unwrap();
        let key = tmp.path().join("app.key");
        sign(args(&dir, &key, true)).unwrap();
        let names: Vec<_> = signed(&dir).files.keys().cloned().collect();
        assert_eq!(
            names,
            [
                "/.well-known/security.txt",
                "/a/app.js",
                "/b/app.js",
                "/index.html"
            ]
        );

        fs::write(tmp.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret"), dir.join("s")).unwrap();
        let err = sign(args(&dir, &key, false)).unwrap_err().to_string();
        assert!(err.contains("outside"), "{err}");
    }
}
