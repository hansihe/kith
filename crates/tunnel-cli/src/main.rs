mod serve;
mod share;
mod sign;

use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use data_encoding::HEXLOWER_PERMISSIVE;
use kith_server::{DEFAULT_INVITE_EXPIRY, InviteOptions, LinkStyle, QrStyle};
use tracing::{info, warn};
use tunnel_core::bundle::BUNDLE_EXTENSION;
use tunnel_core::iroh::{EndpointAddr, EndpointId, SecretKey};
use tunnel_core::iroh_tickets::endpoint::EndpointTicket;
use tunnel_core::kith_proto::{AddLink, Link};
use tunnel_core::{
    AppRouter, Auth, IrohConnector, LocalCa, Password, SignedApps, SocksServer, TargetId,
    id_from_host,
};

#[derive(Parser)]
#[command(name = "kith", about = "Kith tunnel tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the browser-side SOCKS5 proxy for apps reached over iroh, as
    /// the phone app does.
    ///
    /// Apps are served over https only (`https://<id>.alt`), with TLS
    /// ended here by a local CA that the browser has to trust.
    ///
    /// Clients authenticate with the printed password, and a username that
    /// names the app a connection is for, its host `<app id>.alt`: that
    /// reaches the app's own host and its backends only.
    ///
    /// Prints one JSON line with the port, password, hostnames and the CA
    /// (`ca`: base64 DER) on stdout once listening; logs go to stderr.
    Socks {
        /// Address to listen on. Port 0 picks a free port.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        /// Add an app from a `kith://add?...` link (pairs first if it has an
        /// invite), or a bare ticket, endpoint id or `<id>.alt` hostname
        /// (the server picks paired or open mode, e.g. for `dumbpipe
        /// listen-tcp`), or a signed app's `kith://add?app=...&src=...`
        /// link (its files are fetched, verified and served here), or a
        /// signed app's `.kith` bundle file. Repeatable; hostnames are
        /// printed in argument order.
        #[arg(long, required_unless_present = "backend", value_parser = parse_add)]
        add: Vec<Add>,
        /// Add the server behind LINK (as for --add) as a backend of the
        /// app APP (its endpoint id or `<id>.alt` hostname), reached at
        /// `<backend id>.<app id>.alt` with this phone's identity for that
        /// pair. Repeatable; hostnames are printed after those of --add.
        #[arg(long, num_args = 2, value_names = ["APP", "LINK"])]
        backend: Vec<String>,
        /// File with this phone's 32-byte master secret (hex), created if
        /// missing. Per-server identities derive from it, so pairings only
        /// survive a restart with the same file.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Directory (created if missing) where the proxy keeps the direct
        /// addresses it last reached each server on, so the first
        /// connection after a restart can skip the relay, and signed apps'
        /// files, and the local CA. Like the app's storage; without it
        /// addresses and the CA are only kept in memory, and signed apps in
        /// a temporary directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Sign a built web app: hash every file under DIR and write
    /// DIR/kith.manifest, signed with the publisher key. Upload the files
    /// first and kith.manifest last.
    ///
    /// Hidden files and directories (.git, .env) are left out, except
    /// .well-known; symlinks must point inside DIR.
    ///
    /// Prints one JSON line with the app's id, hostname and version (and
    /// its add link, with --src) on stdout.
    Sign {
        /// The build output: every file under it is part of the app.
        dir: PathBuf,
        /// File with the publisher's secret key (hex), outside DIR. The key
        /// is the app's identity and origin: keep it secret and back it
        /// up. Without --key, the key (hex) comes from the
        /// KITH_PUBLISHER_KEY environment variable, e.g. a CI secret.
        #[arg(long)]
        key: Option<PathBuf>,
        /// Create the --key file, as a new key: a new app. Refused if the
        /// file exists; without it, a missing --key file is an error (so a
        /// typo doesn't start a new app).
        #[arg(long, requires = "key")]
        new_key: bool,
        /// Version number; must be higher than the last release's.
        /// Default: the current Unix time in seconds.
        #[arg(long)]
        version: Option<u64>,
        /// File served for page loads of paths that aren't files, for
        /// client-side routing, e.g. /index.html.
        #[arg(long)]
        fallback: Option<String>,
        /// The https URL the files will be served from: written to the
        /// manifest as where updates come from, and used for the add link
        /// printed.
        #[arg(long)]
        src: Option<String>,
        /// The source has the app as this one .kith file (made with `kith
        /// bundle` after signing) next to kith.manifest, as on GitHub
        /// Releases, rather than every file at its path.
        #[arg(long, value_name = "NAME")]
        bundle: Option<String>,
    },
    /// Pack a signed app (a directory `kith sign` signed) into a .kith
    /// bundle: one file with kith.manifest and every file it lists, which
    /// a phone can install without a source.
    ///
    /// Prints one JSON line with the app's id, hostname, version and the
    /// bundle's path on stdout.
    Bundle {
        /// The signed directory.
        dir: PathBuf,
        /// The bundle to write, outside DIR (e.g. notes.kith).
        out: PathBuf,
    },
    /// Signed apps' manifests.
    Manifest {
        #[command(subcommand)]
        command: ManifestCommand,
    },
    /// Share a built web app to your devices: scan the code to install it,
    /// and run the same command again to update it.
    ///
    /// The app is signed in memory and served from this computer over
    /// iroh, to devices with the install secret, while this runs. Devices
    /// keep the app, and check for a newer version when it is opened.
    ///
    /// The first run (without a kith.toml here) makes a new app: a signing
    /// key, kept in ~/.config/kith/keys/ and printed once (keep a copy in
    /// your password manager), and kith.toml with the app's id, DIR and
    /// the install secret, to commit with the project. Later runs find the
    /// key with --key, KITH_PUBLISHER_KEY, kith.toml's signing-key, the
    /// config directory, or ask for it.
    ///
    /// Prints one JSON line with the app's id, hostname, version and link
    /// on stdout; the code and what devices do on stderr.
    Share {
        /// The build output to share. Default: kith.toml's `dir`.
        dir: Option<PathBuf>,
        /// File with the signing key (hex). Without it: KITH_PUBLISHER_KEY,
        /// kith.toml's signing-key, the config directory, or a prompt.
        #[arg(long)]
        key: Option<PathBuf>,
        /// Make a new install secret (in kith.toml). Devices that have the
        /// app stop getting updates until they scan the new code: the only
        /// way to shut a device out.
        #[arg(long)]
        new_install_secret: bool,
        /// Print the QR code for dark text on a light background (default:
        /// light text on dark).
        #[arg(long)]
        light: bool,
    },
    /// Serve a local TCP app in paired mode: only phones that redeemed an
    /// invite get in.
    ///
    /// Prints one JSON line with the server's id and hostname on stdout;
    /// logs (and the invite of --invite) go to stderr.
    Serve(Serve),
}

#[derive(Subcommand)]
enum ManifestCommand {
    /// Verify a kith.manifest and print what it says: a file, a directory
    /// with one, a .kith bundle, a source's base URL, or an app's
    /// `kith://add?app=...` link (with `src` or `share`).
    Show {
        source: String,
        /// List every file and its hash.
        #[arg(long)]
        files: bool,
    },
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
struct Serve {
    #[command(subcommand)]
    command: Option<ServeCommand>,
    /// Address of the app to forward to, e.g. 127.0.0.1:3000.
    #[arg(long, required = true)]
    upstream: Option<SocketAddr>,
    /// Directory for the server's key, allowed phones and invites. The key
    /// is the app's identity: keep this directory and back it up.
    #[arg(long, required = true)]
    state: Option<PathBuf>,
    /// Print an invite (QR code and link) on stderr once the server is
    /// reachable, and keep serving. Takes the options below, as `kith
    /// serve invite` does.
    #[arg(long)]
    invite: bool,
    #[command(flatten)]
    invite_args: InviteArgs,
    /// Expose another local TCP server as `<label>-<server id>.alt`, as raw
    /// bytes (`LABEL=ADDR`, repeatable). Hidden: for the end-to-end checks
    /// until `kith serve` refuses other sites' requests to the upstream
    /// (docs/roadmap.md, exposed hosts, step 4).
    #[arg(long, hide = true, value_name = "LABEL=ADDR", value_parser = serve::parse_expose)]
    expose: Vec<(kith_server::ExposedLabel, SocketAddr)>,
}

/// Options of an invite, for `kith serve invite` and `kith serve
/// --invite`.
#[derive(Args)]
struct InviteArgs {
    /// Shown in `kith serve clients` for phones paired with it.
    #[arg(long)]
    label: Option<String>,
    /// Validity, e.g. 30m, 12h, 1d, or `never`. Default: 1d.
    #[arg(long, value_parser = serve::parse_expiry)]
    expires: Option<serve::Expiry>,
    /// How many phones can use it. Default: 1.
    #[arg(long)]
    uses: Option<u32>,
    /// Print the QR code for dark text on a light background (default:
    /// light text on dark).
    #[arg(long)]
    light: bool,
    /// Put the server's direct addresses (LAN, VPN, IPv6) in the link too,
    /// so phones on the same network can add it without internet. Makes
    /// the QR code bigger and shows those addresses to whoever sees the
    /// link; by default it only has the server's id and relay.
    #[arg(long)]
    full: bool,
}

impl InviteArgs {
    fn is_empty(&self) -> bool {
        self.label.is_none()
            && self.expires.is_none()
            && self.uses.is_none()
            && !self.light
            && !self.full
    }

    fn into_invite(self, qr: bool) -> serve::Invite {
        serve::Invite {
            options: InviteOptions {
                label: self.label,
                expires_in: self.expires.map_or(Some(DEFAULT_INVITE_EXPIRY), |e| e.0),
                uses: self.uses.unwrap_or(1),
                link: if self.full {
                    LinkStyle::Full
                } else {
                    LinkStyle::Short
                },
            },
            qr: qr.then_some(if self.light {
                QrStyle::Light
            } else {
                QrStyle::Dark
            }),
        }
    }
}

#[derive(Subcommand)]
enum ServeCommand {
    /// Create an invite and print its `kith://add?...` link. Works while
    /// the server runs (it waits for a server that is starting to reach
    /// its relay), or with the address it last had.
    Invite {
        /// State directory of the server.
        #[arg(long)]
        state: PathBuf,
        #[command(flatten)]
        args: InviteArgs,
        /// Also print the link as a QR code (on stderr).
        #[arg(long)]
        qr: bool,
    },
    /// List paired phones.
    Clients {
        /// State directory of the server.
        #[arg(long)]
        state: PathBuf,
    },
    /// Remove a paired phone. A running server disconnects it within a
    /// few seconds.
    Remove {
        /// State directory of the server.
        #[arg(long)]
        state: PathBuf,
        /// The phone's id (hex, a unique prefix of it, or `<id>.alt`).
        client: String,
    },
}

fn parse_endpoint(s: &str) -> Result<EndpointAddr, String> {
    if let Ok(ticket) = EndpointTicket::from_str(s) {
        return Ok(ticket.into());
    }
    if let Some(id) = id_from_host(s) {
        return Ok(id.into());
    }
    EndpointId::from_str(s)
        .map(Into::into)
        .map_err(|_| format!("not a ticket, endpoint id or <id>.alt hostname: {s:?}"))
}

fn parse_link(s: &str) -> Result<AddLink, String> {
    match AddLink::from_str(s) {
        Ok(link) => Ok(link),
        Err(link_err) => parse_endpoint(s)
            .map(|addr| AddLink::new(addr, None))
            .map_err(|_| link_err.to_string()),
    }
}

fn parse_any_link(s: &str) -> Result<Link, String> {
    match Link::from_str(s) {
        Ok(link) => Ok(link),
        Err(_) => parse_link(s).map(Link::Server),
    }
}

/// What `kith socks --add` takes.
#[derive(Clone)]
enum Add {
    Link(Link),
    Bundle(PathBuf),
}

fn parse_add(s: &str) -> Result<Add, String> {
    let path = Path::new(s);
    if path.extension().is_some_and(|e| e == BUNDLE_EXTENSION) && path.is_file() {
        return Ok(Add::Bundle(path.to_owned()));
    }
    parse_any_link(s).map(Add::Link)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Socks {
            listen,
            add,
            backend,
            identity,
            data_dir,
        } => {
            let backends = backend
                .chunks(2)
                .map(|pair| {
                    let app = parse_endpoint(&pair[0])
                        .map_err(|e| anyhow::anyhow!("backend app {:?}: {e}", pair[0]))?
                        .id;
                    let link = parse_link(&pair[1])
                        .map_err(|e| anyhow::anyhow!("backend link {:?}: {e}", pair[1]))?;
                    anyhow::ensure!(
                        link.addr().id != app,
                        "{} can't be a backend of itself",
                        app.fmt_short()
                    );
                    Ok((app, link))
                })
                .collect::<anyhow::Result<Vec<_>>>()?;
            socks(listen, add, backends, IrohOptions { identity, data_dir }).await
        }
        Command::Sign {
            dir,
            key,
            new_key,
            version,
            fallback,
            src,
            bundle,
        } => sign::sign(sign::Sign {
            dir,
            key,
            new_key,
            version,
            fallback,
            src,
            bundle,
        }),
        Command::Bundle { dir, out } => sign::bundle(&dir, &out),
        Command::Share {
            dir,
            key,
            new_install_secret,
            light,
        } => {
            share::run(share::Share {
                dir,
                key,
                new_install_secret,
                light,
            })
            .await
        }
        Command::Manifest {
            command: ManifestCommand::Show { source, files },
        } => sign::show(&source, files).await,
        Command::Serve(Serve {
            command: None,
            upstream: Some(upstream),
            state: Some(state),
            invite,
            invite_args,
            expose,
        }) => {
            anyhow::ensure!(
                invite || invite_args.is_empty(),
                "--label, --expires, --uses, --light and --full need --invite"
            );
            let invite = invite.then(|| invite_args.into_invite(true));
            serve::run(upstream, &state, invite, expose).await
        }
        Command::Serve(Serve {
            command: Some(command),
            ..
        }) => match command {
            ServeCommand::Invite { state, args, qr } => {
                anyhow::ensure!(qr || !args.light, "--light needs --qr");
                serve::invite(&state, args.into_invite(qr)).await
            }
            ServeCommand::Clients { state } => serve::clients(&state).await,
            ServeCommand::Remove { state, client } => serve::remove(&state, &client).await,
        },
        Command::Serve(_) => unreachable!("clap requires --upstream and --state"),
    }
}

/// Where `kith socks` keeps what it knows, when going over iroh.
struct IrohOptions {
    identity: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

async fn socks(
    listen: SocketAddr,
    links: Vec<Add>,
    backends: Vec<(EndpointId, AddLink)>,
    options: IrohOptions,
) -> anyhow::Result<()> {
    let pairs = links
        .iter()
        .filter_map(|l| match l {
            Add::Link(Link::Server(l)) => Some(l),
            _ => None,
        })
        .chain(backends.iter().map(|(_, l)| l))
        .any(|l| l.invite.is_some());
    let master = match &options.identity {
        Some(path) => {
            load_or_create_identity(path).with_context(|| format!("identity {}", path.display()))?
        }
        None => {
            if pairs {
                warn!(
                    "no --identity: using a throwaway identity, so pairings won't survive a restart"
                );
            }
            SecretKey::generate().to_bytes()
        }
    };
    let mut connector = IrohConnector::with_n0(master);
    if let Some(dir) = &options.data_dir {
        connector = connector
            .storage_dir(dir)
            .with_context(|| format!("data dir {}", dir.display()))?;
    }
    let connector = Arc::new(connector);
    let (signed_dir, _temp) = match &options.data_dir {
        Some(dir) => (dir.join("signed"), None),
        None => {
            let temp = TempDir::new()?;
            (temp.0.clone(), Some(temp))
        }
    };
    let signed = Arc::new(
        SignedApps::new(&signed_dir).with_context(|| format!("{}", signed_dir.display()))?,
    );
    let mut hosts = Vec::new();
    for link in links {
        let host = match link {
            Add::Link(Link::Server(link)) => {
                let id = link.addr().id;
                let host = connector
                    .add_link(&link)
                    .await
                    .with_context(|| format!("adding {}", id.fmt_short()))?;
                info!(%host, me = %connector.client_id(id), "app added");
                host
            }
            Add::Link(Link::App(link)) => {
                let host = signed
                    .add(&link)
                    .await
                    .with_context(|| format!("adding signed app {}", link.publisher.fmt_short()))?;
                let version = signed.info(link.publisher).map(|i| i.version);
                let src = link.src.as_ref().map(|s| s.as_str());
                info!(%host, ?version, ?src, "signed app added");
                host
            }
            Add::Bundle(path) => {
                let (host, added) = signed
                    .add_bundle(&path)
                    .await
                    .with_context(|| format!("adding bundle {}", path.display()))?;
                info!(%host, ?added, bundle = %path.display(), "signed app added");
                host
            }
        };
        hosts.push(host);
    }
    for (app, link) in backends {
        let target = TargetId::backend(app, link.addr().id);
        let host = connector
            .add_backend_link(app, &link)
            .await
            .with_context(|| format!("adding backend {target}"))?;
        info!(%host, me = %connector.client_id(target), "backend added");
        hosts.push(host);
    }
    let password = Password::random();
    let router = Arc::new(AppRouter {
        iroh: connector.clone(),
        signed,
    });
    let ca = match &options.data_dir {
        Some(dir) => LocalCa::load_or_create(dir),
        None => LocalCa::new(),
    }
    .context("the local CA")?;
    let ca = Arc::new(ca);
    let server = SocksServer::bind(listen, Auth::PerApp(password.clone()), router)
        .await
        .with_context(|| format!("binding {listen}"))?
        .with_tls(ca.clone());
    let addr = server.local_addr()?;

    println!(
        "{}",
        serde_json::json!({
            "host": addr.ip().to_string(),
            "port": addr.port(),
            // The username is the app's host: see `Socks`.
            "password": password.0,
            "hosts": hosts,
            "ca": data_encoding::BASE64.encode(ca.der()),
        })
    );
    info!(%addr, ?hosts, "SOCKS5 proxy listening");

    tokio::select! {
        result = server.serve() => result?,
        _ = shutdown_signal() => {}
    }
    connector.close().await;
    Ok(())
}

/// A directory removed again on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> io::Result<Self> {
        let dir = std::env::temp_dir().join(format!("kith-socks-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// Reads the master secret from `path` (64 hex characters, or 32 raw
/// bytes), or creates one there, readable only by its owner.
fn load_or_create_identity(path: &Path) -> anyhow::Result<[u8; 32]> {
    match fs::read(path) {
        Ok(bytes) => {
            warn_if_readable_by_others(path);
            let raw = if bytes.len() == 32 {
                bytes
            } else {
                HEXLOWER_PERMISSIVE
                    .decode(String::from_utf8_lossy(&bytes).trim().as_bytes())
                    .context("expected 64 hex characters")?
            };
            raw.try_into()
                .map_err(|_| anyhow::anyhow!("expected a 32-byte secret"))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                fs::create_dir_all(dir)?;
            }
            let master = SecretKey::generate().to_bytes();
            // Written in full to a temporary file first, so a crash can't
            // leave an empty identity behind; the link fails rather than
            // replace one created meanwhile.
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            let mut options = fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let written = (|| {
                let mut file = options.open(&tmp)?;
                file.write_all(format!("{}\n", HEXLOWER_PERMISSIVE.encode(&master)).as_bytes())?;
                file.sync_all()?;
                fs::hard_link(&tmp, path)
            })();
            fs::remove_file(&tmp).ok();
            written?;
            info!(path = %path.display(), "created new identity");
            Ok(master)
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn warn_if_readable_by_others(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = fs::metadata(path)
        && meta.permissions().mode() & 0o077 != 0
    {
        warn!(path = %path.display(), "identity is accessible by other users");
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_path: &Path) {}

/// Resolves on ctrl-c or, on unix, SIGTERM.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
                return;
            }
            Err(e) => warn!("can't listen for SIGTERM: {e}"),
        }
    }
    tokio::signal::ctrl_c().await.ok();
}
