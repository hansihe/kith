mod serve;

use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use data_encoding::HEXLOWER_PERMISSIVE;
use kith_server::{InviteOptions, LinkStyle, QrStyle};
use tracing::{info, warn};
use tunnel_core::iroh::{EndpointAddr, EndpointId, SecretKey};
use tunnel_core::iroh_tickets::endpoint::EndpointTicket;
use tunnel_core::kith_proto::AddLink;
use tunnel_core::{
    Connector, Credentials, DirectConnector, IrohConnector, Protocol, SocksServer, id_from_host,
};

#[derive(Parser)]
#[command(name = "kith", about = "Kith tunnel tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the browser-side SOCKS5 proxy, either over iroh (--add,
    /// --dumbpipe) or with direct TCP mappings (--map, to test the browser
    /// side alone).
    ///
    /// Prints one JSON line with the port, credentials and hostnames on
    /// stdout once listening; logs go to stderr.
    Socks {
        /// Address to listen on. Port 0 picks a free port.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        /// Map a hostname to a local address, e.g. myapp.alt=127.0.0.1:3000.
        /// Repeatable.
        #[arg(long = "map", value_parser = parse_mapping,
              required_unless_present_any = ["dumbpipe", "add"],
              conflicts_with_all = ["dumbpipe", "add"])]
        mappings: Vec<(String, SocketAddr)>,
        /// Route an endpoint run by `dumbpipe listen-tcp`. Takes the ticket it
        /// prints, an endpoint id, or a `<id>.alt` hostname (the last two
        /// rely on address lookup). Repeatable; the hostname for each is
        /// printed in the JSON line.
        #[arg(long, value_parser = parse_endpoint)]
        dumbpipe: Vec<EndpointAddr>,
        /// Add an app from a `kith://add?...` link (pairs first if it has an
        /// invite) or a bare ticket (the server picks paired or open mode).
        /// Repeatable; hostnames are printed in argument order, together
        /// with those of --dumbpipe.
        #[arg(long, value_parser = parse_link)]
        add: Vec<AddLink>,
        /// File with this phone's 32-byte master secret (hex), created if
        /// missing. Per-server identities derive from it, so pairings only
        /// survive a restart with the same file.
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Directory (created if missing) where the proxy keeps the direct
        /// addresses it last reached each server on, so the first
        /// connection after a restart can skip the relay. Like the app's
        /// storage; without it they are only kept in memory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Accept clients without authentication. Only for manual testing.
        #[arg(long)]
        no_auth: bool,
    },
    /// Serve a local TCP app in paired mode: only phones that redeemed an
    /// invite get in.
    ///
    /// Prints one JSON line with the server's id and hostname on stdout;
    /// logs (and the invite of --invite) go to stderr.
    Serve(Serve),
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
    /// serve invite` does; it expires after 1d unless --expires says
    /// otherwise.
    #[arg(long)]
    invite: bool,
    #[command(flatten)]
    invite_args: InviteArgs,
}

/// Options of an invite, for `kith serve invite` and `kith serve
/// --invite`.
#[derive(Args)]
struct InviteArgs {
    /// Shown in `kith serve clients` for phones paired with it.
    #[arg(long)]
    label: Option<String>,
    /// Validity, e.g. 30m, 12h, 1d. Default: none for `kith serve
    /// invite`, 1d for `kith serve --invite`.
    #[arg(long, value_parser = serve::parse_duration)]
    expires: Option<Duration>,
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

    fn into_invite(self, default_expiry: Option<Duration>, qr: bool) -> serve::Invite {
        serve::Invite {
            options: InviteOptions {
                label: self.label,
                expires_in: self.expires.or(default_expiry),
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

fn parse_mapping(s: &str) -> Result<(String, SocketAddr), String> {
    let (host, addr) = s
        .split_once('=')
        .ok_or_else(|| format!("expected HOST=ADDR, got {s:?}"))?;
    let addr = addr
        .parse()
        .map_err(|e| format!("bad address {addr:?}: {e}"))?;
    Ok((host.to_owned(), addr))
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    // The raw matches give the order of --dumbpipe and --add relative to
    // each other.
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    match cli.command {
        Command::Socks {
            listen,
            mappings,
            dumbpipe,
            add,
            identity,
            data_dir,
            no_auth,
        } => {
            let args = matches.subcommand_matches("socks").expect("socks command");
            let order = |id| args.indices_of(id).into_iter().flatten();
            let mut targets: Vec<_> = order("dumbpipe")
                .zip(dumbpipe.into_iter().map(Target::Dumbpipe))
                .chain(order("add").zip(add.into_iter().map(Target::Link)))
                .collect();
            targets.sort_by_key(|(index, _)| *index);
            let targets = targets.into_iter().map(|(_, t)| t).collect();
            let iroh = IrohOptions { identity, data_dir };
            socks(listen, mappings, targets, iroh, no_auth).await
        }
        Command::Serve(Serve {
            command: None,
            upstream: Some(upstream),
            state: Some(state),
            invite,
            invite_args,
        }) => {
            anyhow::ensure!(
                invite || invite_args.is_empty(),
                "--label, --expires, --uses, --light and --full need --invite"
            );
            let invite =
                invite.then(|| invite_args.into_invite(Some(serve::STARTUP_INVITE_EXPIRY), true));
            serve::run(upstream, &state, invite).await
        }
        Command::Serve(Serve {
            command: Some(command),
            ..
        }) => match command {
            ServeCommand::Invite { state, args, qr } => {
                anyhow::ensure!(qr || !args.light, "--light needs --qr");
                serve::invite(&state, args.into_invite(None, qr)).await
            }
            ServeCommand::Clients { state } => serve::clients(&state).await,
            ServeCommand::Remove { state, client } => serve::remove(&state, &client).await,
        },
        Command::Serve(_) => unreachable!("clap requires --upstream and --state"),
    }
}

enum Target {
    Dumbpipe(EndpointAddr),
    Link(AddLink),
}

/// Where `kith socks` keeps what it knows, when going over iroh.
struct IrohOptions {
    identity: Option<PathBuf>,
    data_dir: Option<PathBuf>,
}

async fn socks(
    listen: SocketAddr,
    mappings: Vec<(String, SocketAddr)>,
    targets: Vec<Target>,
    options: IrohOptions,
    no_auth: bool,
) -> anyhow::Result<()> {
    let (connector, hosts, iroh): (Arc<dyn Connector>, Vec<String>, _) = if targets.is_empty() {
        let connector = DirectConnector::default();
        for (host, addr) in &mappings {
            connector.hosts.insert(host, *addr);
        }
        let hosts = mappings.into_iter().map(|m| m.0).collect();
        (Arc::new(connector), hosts, None)
    } else {
        let pairs = targets.iter().any(|t| matches!(t, Target::Link(_)));
        let master = match &options.identity {
            Some(path) => load_or_create_identity(path)
                .with_context(|| format!("identity {}", path.display()))?,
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
        let mut hosts = Vec::new();
        for target in targets {
            let (id, host) = match target {
                Target::Dumbpipe(addr) => (addr.id, connector.add(addr, Protocol::Dumbpipe)),
                Target::Link(link) => {
                    let id = link.addr().id;
                    let host = connector
                        .add_link(&link)
                        .await
                        .with_context(|| format!("adding {}", id.fmt_short()))?;
                    (id, host)
                }
            };
            info!(%host, me = %connector.client_id(id), "app added");
            hosts.push(host);
        }
        (connector.clone(), hosts, Some(connector))
    };
    let creds = (!no_auth).then(Credentials::random);
    let server = SocksServer::bind(listen, creds.clone(), connector)
        .await
        .with_context(|| format!("binding {listen}"))?;
    let addr = server.local_addr()?;

    println!(
        "{}",
        serde_json::json!({
            "host": addr.ip().to_string(),
            "port": addr.port(),
            "username": creds.as_ref().map(|c| &c.username),
            "password": creds.as_ref().map(|c| &c.password),
            "hosts": hosts,
        })
    );
    info!(%addr, ?hosts, "SOCKS5 proxy listening");

    tokio::select! {
        result = server.serve() => result?,
        _ = shutdown_signal() => {}
    }
    if let Some(connector) = iroh {
        connector.close().await;
    }
    Ok(())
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
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(path)?;
            file.write_all(format!("{}\n", HEXLOWER_PERMISSIVE.encode(&master)).as_bytes())?;
            file.sync_all()?;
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
