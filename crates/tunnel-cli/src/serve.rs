//! `kith serve`: paired mode in front of a plain TCP app.
//!
//! Everything lives in one state directory, shared by the running server
//! and the commands that manage it:
//!
//! - `secret.key`: the server's key, and so its identity and browser
//!   origin. Losing it unpairs every phone.
//! - `store.json`: allowed phones and outstanding invites ([`FileStore`]).
//! - `addr`: the server's current address as a ticket (relay URL and
//!   direct addresses), kept up to date while it runs, so `kith serve
//!   invite` can print a link. It stays local; links only carry the relay
//!   URL unless asked for `--full`.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use kith_server::{
    ClientRecord, ExposedLabel, FileStore, InviteOptions, KithServer, LinkStyle, QrStyle,
    REACHABLE_TIMEOUT, Store, create_invite, invite_link, load_or_create_secret_key, proxy_to_tcp,
    render_qr,
};
use tracing::{debug, info, warn};
use tunnel_core::iroh::endpoint::presets;
use tunnel_core::iroh::protocol::Router;
use tunnel_core::iroh::{Endpoint, EndpointAddr, EndpointId, Watcher};
use tunnel_core::iroh_tickets::endpoint::EndpointTicket;
use tunnel_core::{host_for, id_from_host};

const KEY_FILE: &str = "secret.key";
const STORE_FILE: &str = "store.json";
const ADDR_FILE: &str = "addr";

/// How often the running server re-checks live connections against the
/// store, so `kith serve remove` takes effect without a restart.
const REVALIDATE_INTERVAL: Duration = Duration::from_secs(3);

/// Runs the server until ctrl-c or SIGTERM. With `invite`, prints one on
/// stderr once phones can reach the server.
pub async fn run(
    upstream: SocketAddr,
    state: &Path,
    invite: Option<Invite>,
    expose: Vec<(ExposedLabel, SocketAddr)>,
) -> anyhow::Result<()> {
    let key_path = state.join(KEY_FILE);
    let key = load_or_create_secret_key(&key_path)
        .with_context(|| format!("server key {}", key_path.display()))?;
    let store = open_store(state)?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await
        .context("binding iroh endpoint")?;
    let id = endpoint.id();

    let server = KithServer::new(store);
    for (label, target) in expose {
        server.expose(label, target);
    }
    let listener = server.listener().expect("taken once");
    tokio::spawn(proxy_to_tcp(listener, upstream));
    let router = server.register(Router::builder(endpoint.clone())).spawn();

    println!(
        "{}",
        serde_json::json!({ "id": id.to_string(), "host": host_for(id) })
    );
    info!(%id, %upstream, state = %state.display(), "serving");

    let invite_task =
        invite.map(|invite| tokio::spawn(startup_invite(server.clone(), endpoint.clone(), invite)));
    let addr_task = tokio::spawn(publish_addr(endpoint, state.join(ADDR_FILE)));
    let revalidate_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(REVALIDATE_INTERVAL);
        loop {
            interval.tick().await;
            if let Err(e) = server.revalidate().await {
                warn!("revalidating connections failed: {e:#}");
            }
        }
    });

    crate::shutdown_signal().await;
    info!("shutting down");
    addr_task.abort();
    revalidate_task.abort();
    if let Some(task) = invite_task {
        task.abort();
    }
    router.shutdown().await.context("shutting down")?;
    Ok(())
}

fn open_store(state: &Path) -> anyhow::Result<FileStore> {
    let path = state.join(STORE_FILE);
    FileStore::open(&path).with_context(|| format!("store {}", path.display()))
}

/// Prints an invite on stderr once phones can reach the server. A short
/// link only works through the relay, so without internet this waits for
/// it as long as it takes; a full link is printed after
/// [`REACHABLE_TIMEOUT`] either way.
async fn startup_invite(server: KithServer, endpoint: Endpoint, invite: Invite) {
    if invite.options.link == LinkStyle::Short
        && tokio::time::timeout(REACHABLE_TIMEOUT, endpoint.online())
            .await
            .is_err()
    {
        warn!("not connected to a relay yet; the invite follows once the server is online");
        endpoint.online().await;
    }
    let (uses, expires_in) = (invite.options.uses, invite.options.expires_in);
    match server.invite(&endpoint, invite.options).await {
        Ok(created) => {
            // Without the code (a full link may not fit), the link still works.
            let qr = created
                .qr_with(invite.qr.unwrap_or_default())
                .unwrap_or_else(|e| format!("({e:#})"));
            let expiry = expires_in.map_or_else(
                || "never expires".to_owned(),
                |d| format!("expires {}", format_time(now().saturating_add(d.as_secs()))),
            );
            let uses = if uses == 1 {
                "1 use".to_owned()
            } else {
                format!("{uses} uses")
            };
            eprintln!(
                "{qr}\nInvite ({uses}, {expiry}): scan the code, or open the link on the phone:\n{created}\n"
            );
        }
        Err(e) => warn!("no invite: {e:#}; make one with `kith serve invite`"),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Keeps `path` holding the endpoint's current address as a ticket.
async fn publish_addr(endpoint: Endpoint, path: PathBuf) {
    let mut watcher = endpoint.watch_addr();
    let mut written = None;
    loop {
        let ticket = EndpointTicket::new(watcher.get()).to_string();
        if written.as_ref() != Some(&ticket) {
            match write_atomically(&path, &ticket) {
                Ok(()) => debug!(path = %path.display(), "address updated"),
                Err(e) => warn!(path = %path.display(), "writing address failed: {e}"),
            }
            written = Some(ticket);
        }
        if watcher.updated().await.is_err() {
            return;
        }
    }
}

fn write_atomically(path: &Path, contents: &str) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, format!("{contents}\n"))?;
    fs::rename(&tmp, path)
}

/// An invite to make: for `kith serve invite`, or `kith serve
/// --invite` (which always prints the QR code).
pub struct Invite {
    pub options: InviteOptions,
    /// Print the link as a QR code too, for this kind of terminal.
    pub qr: Option<QrStyle>,
}

/// Creates an invite and prints its link (and optionally a QR code). The
/// link needs the server's relay, so this waits for a server that is
/// starting.
pub async fn invite(state: &Path, invite: Invite) -> anyhow::Result<()> {
    let id = server_id(state)?;
    let style = invite.options.link;
    // Before creating the invite, so a failure leaves none behind.
    let addr = current_addr(state, id, style).await?;
    let store = open_store(state)?;
    let token = create_invite(&store, invite.options).await?;
    let link = invite_link(addr, token, style);
    println!("{link}");
    if let Some(qr) = invite.qr {
        match render_qr(&link, qr) {
            Ok(qr) => eprintln!("{qr}"),
            Err(e) => warn!("no QR code: {e:#}"),
        }
    }
    Ok(())
}

/// The id from the server's key. Doesn't create a key: a typo in the state
/// directory should not invent a new server.
fn server_id(state: &Path) -> anyhow::Result<EndpointId> {
    let path = state.join(KEY_FILE);
    anyhow::ensure!(
        path.exists(),
        "no server key at {}; start `kith serve --state {}` first",
        path.display(),
        state.display()
    );
    Ok(load_or_create_secret_key(&path)?.public())
}

/// The server's address from the `addr` file, once it has a relay URL.
/// Waits up to [`REACHABLE_TIMEOUT`] for a server that is starting; after
/// that a short link is an error, and a full one makes do with the direct
/// addresses.
async fn current_addr(
    state: &Path,
    id: EndpointId,
    style: LinkStyle,
) -> anyhow::Result<EndpointAddr> {
    let path = state.join(ADDR_FILE);
    let deadline = tokio::time::Instant::now() + REACHABLE_TIMEOUT;
    let mut waiting = false;
    loop {
        let addr = fs::read_to_string(&path)
            .ok()
            .and_then(|s| EndpointTicket::from_str(s.trim()).ok())
            .map(|ticket| ticket.endpoint_addr().clone())
            .filter(|addr| addr.id == id);
        if let Some(addr) = &addr
            && addr.relay_urls().next().is_some()
        {
            return Ok(addr.clone());
        }
        if tokio::time::Instant::now() >= deadline {
            return match addr {
                Some(addr) if style == LinkStyle::Full && addr.ip_addrs().next().is_some() => {
                    warn!(
                        "the server has no relay, so the link only works where its direct addresses are reachable"
                    );
                    Ok(addr)
                }
                _ => Err(anyhow::anyhow!(
                    "no relay address for the server in {} after {}s, so phones couldn't reach it; is `kith serve --state {}` running and online?",
                    path.display(),
                    REACHABLE_TIMEOUT.as_secs(),
                    state.display()
                )),
            };
        }
        if !waiting {
            info!("waiting for the server to connect to a relay");
            waiting = true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Prints the allowed phones.
pub async fn clients(state: &Path) -> anyhow::Result<()> {
    let store = open_store(state)?;
    let clients = store.list_clients().await?;
    if clients.is_empty() {
        eprintln!("no paired phones");
        return Ok(());
    }
    println!("{:<64}  {:<20}  {:<17}  LAST SEEN", "ID", "LABEL", "ADDED");
    for ClientRecord {
        id,
        label,
        added_at,
        last_seen,
    } in clients
    {
        println!(
            "{id}  {:<20}  {:<17}  {}",
            label.as_deref().unwrap_or("-"),
            format_time(added_at),
            last_seen.map_or_else(|| "never".to_owned(), format_time),
        );
    }
    Ok(())
}

/// Removes a phone from the allowed list. A running server disconnects it
/// on its next revalidation.
pub async fn remove(state: &Path, client: &str) -> anyhow::Result<()> {
    let store = open_store(state)?;
    let id = resolve_client(&store, client).await?;
    anyhow::ensure!(store.remove_client(id).await?, "{id} is not a paired phone");
    println!("removed {id}");
    eprintln!(
        "a running `kith serve` disconnects it within {}s",
        REVALIDATE_INTERVAL.as_secs()
    );
    Ok(())
}

/// Accepts a full id (hex or `<z32>.alt`), or an unambiguous prefix of
/// the hex id as shown in logs.
async fn resolve_client(store: &FileStore, s: &str) -> anyhow::Result<EndpointId> {
    if let Some(id) = id_from_host(s).or_else(|| EndpointId::from_str(s).ok()) {
        return Ok(id);
    }
    let prefix = s.to_ascii_lowercase();
    let matches: Vec<_> = store
        .list_clients()
        .await?
        .into_iter()
        .map(|c| c.id)
        .filter(|id| !prefix.is_empty() && id.to_string().starts_with(&prefix))
        .collect();
    match matches[..] {
        [id] => Ok(id),
        [] => anyhow::bail!("no paired phone matches {s:?}"),
        _ => anyhow::bail!("{s:?} matches several phones; give more of the id"),
    }
}

/// `YYYY-MM-DD HH:MMZ` in UTC.
fn format_time(unix: u64) -> String {
    let (days, secs) = (unix / 86_400, unix % 86_400);
    // Civil from days, after Howard Hinnant's algorithm.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60
    )
}

/// How long an invite is valid; `None`: it never expires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expiry(pub Option<Duration>);

/// Parses `--expose`'s `LABEL=ADDR`.
pub fn parse_expose(s: &str) -> Result<(ExposedLabel, SocketAddr), String> {
    let (label, addr) = s
        .split_once('=')
        .ok_or_else(|| format!("{s:?}: expected LABEL=ADDR"))?;
    let label = label.parse().map_err(|e| format!("{e}"))?;
    let addr = addr
        .parse()
        .map_err(|e| format!("{addr:?}: not an address: {e}"))?;
    Ok((label, addr))
}

/// Parses `never`, or a duration for [`parse_duration`].
pub fn parse_expiry(s: &str) -> Result<Expiry, String> {
    match s.trim() {
        "never" => Ok(Expiry(None)),
        s => parse_duration(s).map(|d| Expiry(Some(d))),
    }
}

/// Parses `30s`, `30m`, `12h`, `1d` or `2w`.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (number, unit) = s.split_at(split);
    let number: u64 = number
        .parse()
        .map_err(|_| format!("expected a number and a unit (s, m, h, d, w), got {s:?}"))?;
    let unit_secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        "w" => 7 * 86_400,
        _ => {
            return Err(format!(
                "unknown unit {unit:?} in {s:?}; use s, m, h, d or w"
            ));
        }
    };
    Ok(Duration::from_secs(number.saturating_mul(unit_secs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("30m"), Ok(Duration::from_secs(1800)));
        assert_eq!(parse_duration("1d"), Ok(Duration::from_secs(86_400)));
        assert_eq!(parse_duration("45s"), Ok(Duration::from_secs(45)));
        for bad in ["", "m", "30", "30x", "-1d", "1.5h"] {
            assert!(parse_duration(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_expiry("never"), Ok(Expiry(None)));
        assert_eq!(
            parse_expiry("12h"),
            Ok(Expiry(Some(Duration::from_secs(43_200))))
        );
        assert!(parse_expiry("forever").is_err());
    }

    #[test]
    fn times() {
        assert_eq!(format_time(0), "1970-01-01 00:00Z");
        assert_eq!(format_time(951_825_600), "2000-02-29 12:00Z");
        assert_eq!(format_time(1_792_368_000), "2026-10-19 00:00Z");
    }
}
