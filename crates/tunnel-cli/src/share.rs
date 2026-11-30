//! `kith share`: a built web app onto your devices by scanning a code, and
//! updated by running the same command again (see docs/design.md,
//! "Sharing from your own machine").
//!
//! The app is a signed app whose source is this computer, over iroh: the
//! endpoint's key is the signing key, and phones need the install secret.
//!
//! - `kith.toml`, in the project (the current directory): the app's id,
//!   the directory to share and the install secret; optionally the
//!   signing key. Made on the first run, with a new key.
//! - `<config dir>/keys/<app id>.key`: the signing key, by default; and
//!   `<app id>.manifest` next to it, the last version shared, so a run
//!   without changes keeps its version.

use std::fs;
use std::io::{self, BufRead, IsTerminal};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use data_encoding::HEXLOWER;
use kith_server::iroh::endpoint::presets;
use kith_server::iroh::protocol::Router;
use kith_server::iroh::{Endpoint, PublicKey, SecretKey};
use kith_server::{
    QrStyle, REACHABLE_TIMEOUT, ShareEvent, ShareServer, render_qr, save_new_secret_key,
};
use toml_edit::{DocumentMut, value};
use tracing::warn;
use tunnel_core::host_for;
use tunnel_core::kith_proto::{AppLink, InstallSecret, Manifest, SignedManifest};

use crate::sign::{KEY_ENV, collect};

/// The project's file, in the current directory.
pub const PROJECT_FILE: &str = "kith.toml";

/// In front of a signing key as `kith share` prints it, so people,
/// password managers and secret scanners can tell what it is.
pub const KEY_PREFIX: &str = "kith-secret-key-";

pub struct Share {
    pub dir: Option<PathBuf>,
    pub key: Option<PathBuf>,
    pub new_install_secret: bool,
    pub light: bool,
}

/// Signs the app in memory and serves it until ctrl-c or SIGTERM.
pub async fn run(args: Share) -> anyhow::Result<()> {
    let config = config_dir()?;
    let env_key = std::env::var(KEY_ENV).ok();
    let prepared = prepare(
        &args,
        Path::new(PROJECT_FILE),
        &config,
        env_key.as_deref(),
        &mut ask_for_key,
    )?;
    let style = if args.light {
        QrStyle::Light
    } else {
        QrStyle::Dark
    };
    serve(prepared, style).await
}

/// Kith's directory in the user's config directory:
/// `$XDG_CONFIG_HOME/kith`, else `~/.config/kith`.
fn config_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("kith"));
    }
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .context("neither XDG_CONFIG_HOME nor HOME is set")?;
    Ok(PathBuf::from(home).join(".config/kith"))
}

fn key_path(config: &Path, app: PublicKey) -> PathBuf {
    config.join("keys").join(format!("{}.key", app.to_z32()))
}

fn manifest_path(config: &Path, app: PublicKey) -> PathBuf {
    config
        .join("keys")
        .join(format!("{}.manifest", app.to_z32()))
}

/// What [`serve`] serves.
struct Prepared {
    key: SecretKey,
    secret: InstallSecret,
    /// The shared directory, canonical.
    root: PathBuf,
    manifest: SignedManifest,
    /// Whether the files changed since the last run (a new version).
    changed: bool,
    bytes: u64,
}

/// Reads or makes `project`, finds the key, and signs the directory.
/// `ask` asks the user for the key, when there's a terminal.
fn prepare(
    args: &Share,
    project: &Path,
    config: &Path,
    env_key: Option<&str>,
    ask: &mut dyn FnMut(PublicKey) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<Prepared> {
    let base = project.parent().unwrap_or(Path::new(""));
    let (key, mut project, dir) = match Project::load(project)? {
        Some(project) => {
            let key = find_key(args, env_key, &project, config, ask)?;
            let dir = args.dir.clone().unwrap_or_else(|| base.join(&project.dir));
            (key, project, dir)
        }
        None => {
            let Some(dir) = args.dir.clone() else {
                anyhow::bail!(
                    "no {PROJECT_FILE} here. To share an app for the first time, give its build \
                     output: `kith share ./dist`"
                );
            };
            // Before anything is made: a typo shouldn't make an app.
            anyhow::ensure!(dir.is_dir(), "{} isn't a directory", dir.display());
            let key = match explicit_key(args, env_key)? {
                Some(key) => key,
                None => new_key(config)?,
            };
            let relative = relative_to(&dir, base);
            let project = Project::create(project, key.public(), &relative)?;
            eprintln!(
                "{} has the app's id and install secret: commit it with the project.",
                project.path.display()
            );
            (key, project, dir)
        }
    };
    if args.new_install_secret {
        project.set_secret(InstallSecret::generate())?;
        eprintln!(
            "New install secret in {}. Devices that have the app get updates again once they \
             scan the new code.",
            project.path.display()
        );
    }
    let root = fs::canonicalize(&dir).with_context(|| format!("{}", dir.display()))?;
    let previous = fs::read(manifest_path(config, project.app))
        .ok()
        .and_then(|raw| SignedManifest::verify(&raw, Some(project.app)).ok());
    let (manifest, changed, bytes) = sign(&key, &root, project.fallback.clone(), previous)?;
    let saved = manifest_path(config, project.app);
    if changed && let Err(e) = write_private(&saved, manifest.as_bytes()) {
        warn!(path = %saved.display(), "keeping the version shared: {e}");
    }
    Ok(Prepared {
        key,
        secret: project.secret,
        root,
        manifest,
        changed,
        bytes,
    })
}

/// A key given for this run: `--key`, or [`KEY_ENV`].
fn explicit_key(args: &Share, env_key: Option<&str>) -> anyhow::Result<Option<SecretKey>> {
    if let Some(path) = &args.key {
        let text = fs::read_to_string(path).with_context(|| format!("key {}", path.display()))?;
        return parse_key(&text)
            .map(Some)
            .with_context(|| format!("key {}", path.display()));
    }
    match env_key {
        Some(text) => parse_key(text).map(Some).context(KEY_ENV),
        None => Ok(None),
    }
}

/// Makes a new signing key, a new app, kept in the config directory.
fn new_key(config: &Path) -> anyhow::Result<SecretKey> {
    let key = SecretKey::generate();
    let path = key_path(config, key.public());
    save_new_secret_key(&path, &key).with_context(|| format!("saving {}", path.display()))?;
    eprintln!(
        "New app {}.\nSigning key: {}\n  Anyone with this key can update the app on every device \
         that has it.\n  Without it you can never update the app: a new key is a new app.\n  Saved \
         in {}. Keep a copy in your password manager.",
        key.public().to_z32(),
        print_key(&key),
        path.display()
    );
    Ok(key)
}

/// The key for `project`'s app: `--key`, [`KEY_ENV`], `signing-key`, the
/// config directory, or else asked for (and then kept in the config
/// directory).
fn find_key(
    args: &Share,
    env_key: Option<&str>,
    project: &Project,
    config: &Path,
    ask: &mut dyn FnMut(PublicKey) -> anyhow::Result<Option<String>>,
) -> anyhow::Result<SecretKey> {
    let app = project.app;
    let saved = key_path(config, app);
    let key = if let Some(key) = explicit_key(args, env_key)? {
        key
    } else if let Some(text) = &project.signing_key {
        if tracked_by_git(&project.path) {
            eprintln!(
                "Warning: {} has the signing key, and git tracks it: anyone who can read the \
                 repository can update the app.",
                project.path.display()
            );
        }
        parse_key(text).with_context(|| format!("signing-key in {}", project.path.display()))?
    } else if saved.exists() {
        let text = fs::read_to_string(&saved).with_context(|| format!("{}", saved.display()))?;
        parse_key(&text).with_context(|| format!("key {}", saved.display()))?
    } else if let Some(text) = ask(app)? {
        let key = parse_key(&text)?;
        anyhow::ensure!(
            key.public() == app,
            "that's the key of app {}, not of this one ({})",
            key.public().to_z32(),
            app.to_z32()
        );
        match save_new_secret_key(&saved, &key) {
            Ok(()) => eprintln!("Saved in {}.", saved.display()),
            Err(e) => warn!(path = %saved.display(), "not saved: {e}"),
        }
        key
    } else {
        anyhow::bail!(
            "no signing key for app {}. Give it with --key <file>, in {KEY_ENV} or as kith.toml's \
             signing-key, put it in {}, or run this in a terminal to be asked for it",
            app.to_z32(),
            saved.display()
        );
    };
    anyhow::ensure!(
        key.public() == app,
        "the signing key is app {}'s, but {} is for app {}",
        key.public().to_z32(),
        project.path.display(),
        app.to_z32()
    );
    Ok(key)
}

/// Asks for the key without echo, if there's a terminal.
fn ask_for_key(app: PublicKey) -> anyhow::Result<Option<String>> {
    if !io::stdin().is_terminal() {
        return Ok(None);
    }
    let prompt = format!("Signing key of app {} ({KEY_PREFIX}…): ", app.fmt_short());
    read_hidden(&prompt).map(Some).context("reading the key")
}

#[cfg(unix)]
fn read_hidden(prompt: &str) -> io::Result<String> {
    use std::os::fd::AsRawFd;
    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    eprint!("{prompt}");
    let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: tcgetattr fills the struct, or fails and we don't read it.
    if unsafe { libc::tcgetattr(fd, term.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: initialised by the successful tcgetattr above.
    let original = unsafe { term.assume_init() };
    let mut hidden = original;
    hidden.c_lflag &= !libc::ECHO;
    hidden.c_lflag |= libc::ECHONL;
    // SAFETY: a valid termios for this fd.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &hidden) };
    let mut line = String::new();
    let read = stdin.lock().read_line(&mut line);
    // SAFETY: as above.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
    read?;
    Ok(line.trim().to_owned())
}

#[cfg(not(unix))]
fn read_hidden(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// A key as printed ([`print_key`]), or plain hex.
fn parse_key(text: &str) -> anyhow::Result<SecretKey> {
    let text = text.trim();
    let hex = text.strip_prefix(KEY_PREFIX).unwrap_or(text);
    SecretKey::from_str(hex).map_err(|e| anyhow::anyhow!("not a signing key: {e}"))
}

fn print_key(key: &SecretKey) -> String {
    format!("{KEY_PREFIX}{}", HEXLOWER.encode(&key.to_bytes()))
}

/// Whether git tracks `path` (false where there's no git).
fn tracked_by_git(path: &Path) -> bool {
    let (dir, name) = match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => (dir, name),
        (_, Some(name)) => (Path::new("."), name),
        _ => return false,
    };
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// `dir` as written in `kith.toml`: relative to `base` when it's under
/// it, with `/` separators.
fn relative_to(dir: &Path, base: &Path) -> String {
    let dir = dir.strip_prefix(base).unwrap_or(dir);
    let parts: Vec<_> = dir
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        ".".to_owned()
    } else if dir.is_absolute() {
        dir.display().to_string()
    } else {
        parts.join("/")
    }
}

/// Signs the files under `root`, keeping `previous`'s version (and the
/// manifest itself) when nothing changed. Returns the manifest, whether
/// it is new, and the files' total size.
fn sign(
    key: &SecretKey,
    root: &Path,
    fallback: Option<String>,
    previous: Option<SignedManifest>,
) -> anyhow::Result<(SignedManifest, bool, u64)> {
    let mut files = Default::default();
    let mut hidden = Vec::new();
    collect(root, root, &mut files, &mut hidden)?;
    if !hidden.is_empty() {
        eprintln!("Left out hidden files: {}", hidden.join(", "));
    }
    anyhow::ensure!(!files.is_empty(), "no files in {}", root.display());
    let mut bytes = 0;
    for path in files.keys() {
        bytes += fs::metadata(root.join(path.trim_start_matches('/')))?.len();
    }
    let manifest = Manifest {
        version: 0,
        fallback,
        source: None,
        bundle: None,
        files,
    };
    let mut after = 0;
    if let Some(previous) = previous {
        let same = Manifest {
            version: 0,
            ..previous.manifest().clone()
        };
        if same == manifest {
            return Ok((previous, false, bytes));
        }
        after = previous.version() + 1;
    }
    // Seconds since the epoch, as `kith sign`: newer with every run.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("clock before 1970")?
        .as_secs();
    let version = now.max(after);
    let signed = SignedManifest::sign(
        key,
        Manifest {
            version,
            ..manifest
        },
    )?;
    Ok((signed, true, bytes))
}

/// Writes `contents` to `path` (owner-only on unix), replacing it.
fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = (|| {
        use std::io::Write;
        let mut file = options.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        fs::remove_file(&tmp).ok();
    }
    written
}

/// `kith.toml`.
struct Project {
    path: PathBuf,
    doc: DocumentMut,
    app: PublicKey,
    /// As written: relative to the file's directory.
    dir: String,
    secret: InstallSecret,
    signing_key: Option<String>,
    fallback: Option<String>,
}

impl Project {
    /// The project at `path`, if there is one.
    fn load(path: &Path) -> anyhow::Result<Option<Self>> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
        };
        let doc: DocumentMut = text
            .parse()
            .with_context(|| format!("{}", path.display()))?;
        let at = |what: &str| format!("{what} in {}", path.display());
        let string = |name: &str| -> anyhow::Result<Option<String>> {
            match doc.get(name) {
                None => Ok(None),
                Some(item) => item
                    .as_str()
                    .map(|s| Some(s.to_owned()))
                    .with_context(|| format!("{}: expected a string", at(name))),
            }
        };
        let required = |name: &str| -> anyhow::Result<String> {
            string(name)?.with_context(|| format!("{} is missing", at(name)))
        };
        let app = required("app")?;
        let app = PublicKey::from_z32(&app)
            .or_else(|_| app.parse())
            .map_err(|_| anyhow::anyhow!("{}: not an app id", at("app")))?;
        let secret = required("install-secret")?
            .parse()
            .with_context(|| at("install-secret"))?;
        for (name, _) in doc.iter() {
            if !["app", "dir", "install-secret", "signing-key", "fallback"].contains(&name) {
                warn!("{}: unknown, ignored", at(name));
            }
        }
        Ok(Some(Self {
            path: path.to_owned(),
            app,
            dir: required("dir")?,
            secret,
            signing_key: string("signing-key")?,
            fallback: string("fallback")?,
            doc,
        }))
    }

    /// Writes a new project at `path`, with a new install secret; fails
    /// if there is one.
    fn create(path: &Path, app: PublicKey, dir: &str) -> anyhow::Result<Self> {
        let secret = InstallSecret::generate();
        let text = format!(
            "# `kith share` shares this app to your devices. Commit this file with the\n\
             # project: anyone who has it (or the code) can install the app.\n\
             app = \"{}\"\n\
             dir = {}\n\
             install-secret = \"{secret}\"\n\
             # fallback = \"/index.html\"  # for page loads of other paths (client-side routing)\n\
             # signing-key = \"{KEY_PREFIX}…\"  # optional: anyone with this file can update the app\n",
            app.to_z32(),
            value(dir),
        );
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        Ok(Self::load(path)?.expect("just written"))
    }

    /// Replaces the install secret, in the file too.
    fn set_secret(&mut self, secret: InstallSecret) -> anyhow::Result<()> {
        self.doc["install-secret"] = value(secret.to_string());
        let tmp = self.path.with_extension("toml.tmp");
        fs::write(&tmp, self.doc.to_string())
            .and_then(|()| fs::rename(&tmp, &self.path))
            .with_context(|| format!("writing {}", self.path.display()))?;
        self.secret = secret;
        Ok(())
    }
}

/// Serves `prepared` until ctrl-c or SIGTERM, saying when devices get it.
async fn serve(prepared: Prepared, style: QrStyle) -> anyhow::Result<()> {
    let Prepared {
        key,
        secret,
        root,
        manifest,
        changed,
        bytes,
    } = prepared;
    let id = key.public();
    let version = manifest.version();
    let files = manifest.manifest().files.len();
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await
        .context("binding iroh endpoint")?;
    let share = ShareServer::new(manifest, root, secret);
    let mut events = share.events();
    let router = share.register(Router::builder(endpoint.clone())).spawn();

    let link = AppLink::shared(id, secret).to_string();
    println!(
        "{}",
        serde_json::json!({
            "app": id.to_z32(),
            "host": host_for(id),
            "version": version,
            "link": link,
        })
    );
    let what = if changed {
        format!("Signed version {version}")
    } else {
        format!("Version {version}, unchanged since the last run")
    };
    let qr = render_qr(&link, style).unwrap_or_else(|e| format!("({e:#})"));
    eprintln!(
        "{what} ({files} {}, {}). Scan to install or update:\n{qr}\n{link}",
        if files == 1 { "file" } else { "files" },
        human_size(bytes)
    );

    let online = tokio::spawn(async move {
        if tokio::time::timeout(REACHABLE_TIMEOUT, endpoint.online())
            .await
            .is_err()
        {
            eprintln!(
                "Not connected to a relay yet: devices can't reach this computer until it is."
            );
        }
    });
    let mut told = false;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(ShareEvent::Done { version: v }) if v == version => {
                    eprintln!("✓ A device installed version {version}.");
                    if !told {
                        eprintln!("  Safe to stop (Ctrl+C), or scan the code on more devices.");
                        told = true;
                    }
                }
                Ok(ShareEvent::Done { .. }) => {}
                Ok(ShareEvent::Refused) => eprintln!(
                    "A device was refused: it has an old install secret, and needs the new code."
                ),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = crate::shutdown_signal() => break,
        }
    }
    online.abort();
    router.shutdown().await.context("shutting down")?;
    Ok(())
}

/// `340 KB`, `1.2 MB`: decimal units, as file managers show.
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut size = bytes as f64 / 1000.0;
    let mut unit = 0;
    while size >= 1000.0 && unit + 1 < UNITS.len() {
        size /= 1000.0;
        unit += 1;
    }
    if size < 10.0 {
        format!("{size:.1} {}", UNITS[unit])
    } else {
        format!("{size:.0} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Setup {
        _tmp: tempfile::TempDir,
        project: PathBuf,
        config: PathBuf,
        dist: PathBuf,
    }

    fn setup() -> Setup {
        let tmp = tempfile::tempdir().unwrap();
        let dist = tmp.path().join("dist");
        fs::create_dir(&dist).unwrap();
        fs::write(dist.join("index.html"), "<p>hi").unwrap();
        Setup {
            project: tmp.path().join(PROJECT_FILE),
            config: tmp.path().join("config"),
            dist,
            _tmp: tmp,
        }
    }

    fn args(dir: Option<&Path>) -> Share {
        Share {
            dir: dir.map(Path::to_owned),
            key: None,
            new_install_secret: false,
            light: false,
        }
    }

    fn no_terminal(_: PublicKey) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    fn run(s: &Setup, args: &Share, env_key: Option<&str>) -> anyhow::Result<Prepared> {
        prepare(args, &s.project, &s.config, env_key, &mut no_terminal)
    }

    #[test]
    fn first_run_makes_the_app_and_later_runs_find_it() {
        let s = setup();
        // Without kith.toml, a directory is needed.
        let err = run(&s, &args(None), None).err().unwrap().to_string();
        assert!(err.contains("kith share ./dist"), "{err}");
        let err = run(&s, &args(Some(&s.dist.join("nope"))), None)
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("isn't a directory"), "{err}");
        assert!(!s.project.exists() && !s.config.exists());

        let first = run(&s, &args(Some(&s.dist)), None).unwrap();
        let app = first.key.public();
        assert!(first.changed);
        assert_eq!(first.bytes, 5);
        assert!(key_path(&s.config, app).exists());
        assert!(manifest_path(&s.config, app).exists());
        let text = fs::read_to_string(&s.project).unwrap();
        assert!(
            text.contains(&format!("app = \"{}\"", app.to_z32())),
            "{text}"
        );
        assert!(text.contains("dir = \"dist\""), "{text}");
        assert!(text.contains(&format!("install-secret = \"{}\"", first.secret)));
        assert!(!text.contains(&HEXLOWER.encode(&first.key.to_bytes())));

        // Nothing changed: the same manifest, version and all.
        let second = run(&s, &args(None), None).unwrap();
        assert_eq!(second.key.public(), app);
        assert!(!second.changed);
        assert_eq!(second.manifest.as_bytes(), first.manifest.as_bytes());
        assert_eq!(second.secret, first.secret);

        // A change is a newer version.
        fs::write(s.dist.join("app.js"), "1").unwrap();
        let third = run(&s, &args(None), None).unwrap();
        assert!(third.changed);
        assert!(third.manifest.version() > first.manifest.version());
        assert_eq!(third.manifest.manifest().files.len(), 2);
    }

    #[test]
    fn keys_come_from_where_they_are_kept() {
        let s = setup();
        let first = run(&s, &args(Some(&s.dist)), None).unwrap();
        let app = first.key.public();
        let printed = print_key(&first.key);
        fs::rename(key_path(&s.config, app), s.config.join("moved.key")).unwrap();

        // No key anywhere, and no terminal to ask on.
        let err = run(&s, &args(None), None).err().unwrap().to_string();
        assert!(err.contains("no signing key"), "{err}");

        // From the environment, printed or plain hex.
        let plain = HEXLOWER.encode(&first.key.to_bytes());
        for text in [&printed, &plain] {
            assert_eq!(run(&s, &args(None), Some(text)).unwrap().key.public(), app);
        }
        // Another app's key is refused.
        let other = print_key(&SecretKey::generate());
        let err = run(&s, &args(None), Some(&other))
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("is for app"), "{err}");

        // From --key.
        let with_file = Share {
            key: Some(s.config.join("moved.key")),
            ..args(None)
        };
        assert_eq!(run(&s, &with_file, None).unwrap().key.public(), app);

        // From kith.toml.
        let text = fs::read_to_string(&s.project).unwrap();
        fs::write(&s.project, format!("{text}signing-key = \"{printed}\"\n")).unwrap();
        assert_eq!(run(&s, &args(None), None).unwrap().key.public(), app);
        fs::write(&s.project, text).unwrap();

        // Asked for, then kept in the config directory.
        let mut asked = 0;
        let mut ask = |id: PublicKey| {
            assert_eq!(id, app);
            asked += 1;
            Ok(Some(printed.clone()))
        };
        let got = prepare(&args(None), &s.project, &s.config, None, &mut ask).unwrap();
        assert_eq!(got.key.public(), app);
        assert_eq!(asked, 1);
        assert!(key_path(&s.config, app).exists());
        run(&s, &args(None), None).unwrap();
    }

    #[test]
    fn a_new_install_secret_keeps_the_rest_of_kith_toml() {
        let s = setup();
        let first = run(&s, &args(Some(&s.dist)), None).unwrap();
        let text = fs::read_to_string(&s.project).unwrap();
        fs::write(&s.project, format!("# mine\n{text}")).unwrap();
        let renewed = Share {
            new_install_secret: true,
            ..args(None)
        };
        let second = run(&s, &renewed, None).unwrap();
        assert_ne!(second.secret, first.secret);
        let text = fs::read_to_string(&s.project).unwrap();
        assert!(text.starts_with("# mine\n"), "{text}");
        assert!(text.contains("# fallback"), "{text}");
        assert!(text.contains(&second.secret.to_string()), "{text}");
        assert_eq!(run(&s, &args(None), None).unwrap().secret, second.secret);
    }

    #[test]
    fn sizes() {
        assert_eq!(human_size(5), "5 bytes");
        assert_eq!(human_size(1_234), "1.2 KB");
        assert_eq!(human_size(340_000), "340 KB");
        assert_eq!(human_size(12_500_000), "12 MB");
    }

    #[test]
    fn dirs_as_written() {
        assert_eq!(relative_to(Path::new("./dist"), Path::new("")), "dist");
        assert_eq!(relative_to(Path::new("a/./b"), Path::new("")), "a/b");
        assert_eq!(relative_to(Path::new("."), Path::new("")), ".");
        assert_eq!(relative_to(Path::new("/p/dist"), Path::new("/p")), "dist");
        assert_eq!(
            relative_to(Path::new("/q/dist"), Path::new("/p")),
            "/q/dist"
        );
    }
}
