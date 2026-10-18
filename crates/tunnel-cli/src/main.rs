use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Context;
use clap::{Parser, Subcommand};
use tunnel_core::iroh::endpoint::presets;
use tunnel_core::iroh::{Endpoint, EndpointAddr, EndpointId};
use tunnel_core::iroh_tickets::endpoint::EndpointTicket;
use tunnel_core::{
    Connector, Credentials, DirectConnector, IrohConnector, Protocol, SocksServer, id_from_host,
};

#[derive(Parser)]
#[command(about = "iroh-direct-browser tunnel tools")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the browser-side SOCKS5 proxy, either over iroh (--dumbpipe) or
    /// with direct TCP mappings (--map, to test the browser side alone).
    ///
    /// Prints one JSON line with the port, credentials and hostnames on
    /// stdout once listening; logs go to stderr.
    Socks {
        /// Address to listen on. Port 0 picks a free port.
        #[arg(long, default_value = "127.0.0.1:0")]
        listen: SocketAddr,
        /// Map a hostname to a local address, e.g. myapp.iroh=127.0.0.1:3000.
        /// Repeatable.
        #[arg(long = "map", value_parser = parse_mapping,
              required_unless_present = "dumbpipe", conflicts_with = "dumbpipe")]
        mappings: Vec<(String, SocketAddr)>,
        /// Route an endpoint run by `dumbpipe listen-tcp`. Takes the ticket it
        /// prints, an endpoint id, or a `<id>.iroh` hostname (the last two
        /// rely on address lookup). Repeatable; the hostname for each is
        /// printed in the JSON line.
        #[arg(long, value_parser = parse_endpoint)]
        dumbpipe: Vec<EndpointAddr>,
        /// Accept clients without authentication. Only for manual testing.
        #[arg(long)]
        no_auth: bool,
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
        .map_err(|_| format!("not a ticket, endpoint id or <id>.iroh hostname: {s:?}"))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    match Cli::parse().command {
        Command::Socks {
            listen,
            mappings,
            dumbpipe,
            no_auth,
        } => {
            let (connector, hosts, endpoint): (Arc<dyn Connector>, Vec<String>, _) =
                if dumbpipe.is_empty() {
                    let connector = DirectConnector::default();
                    for (host, addr) in &mappings {
                        connector.hosts.insert(host, *addr);
                    }
                    let hosts = mappings.into_iter().map(|m| m.0).collect();
                    (Arc::new(connector), hosts, None)
                } else {
                    let endpoint = Endpoint::builder(presets::N0)
                        .bind()
                        .await
                        .context("binding iroh endpoint")?;
                    tracing::info!(id = %endpoint.id(), "iroh endpoint bound");
                    let connector = IrohConnector::new(endpoint.clone());
                    let hosts = dumbpipe
                        .into_iter()
                        .map(|addr| connector.add(addr, Protocol::Dumbpipe))
                        .collect();
                    (Arc::new(connector), hosts, Some(endpoint))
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
            tracing::info!(%addr, ?hosts, "SOCKS5 proxy listening");

            tokio::select! {
                result = server.serve() => result?,
                _ = tokio::signal::ctrl_c() => {}
            }
            if let Some(endpoint) = endpoint {
                endpoint.close().await;
            }
        }
    }
    Ok(())
}
