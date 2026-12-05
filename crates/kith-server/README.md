# kith-server

The server side of [Kith](https://github.com/hansihe/kith)'s paired mode, as
a library. Kith serves web apps over [iroh](https://iroh.computer) to an
Android app that loads them at `https://<endpoint id>.alt`; phones pair with
a server through an invite link or QR code.

This crate:

- plugs into your app's own iroh endpoint as two protocol handlers
  (`kith/0` and `kith-pair/0`), so the endpoint can run other protocols too;
- keeps the allowed phones and invites in a `Store` (`FileStore`, a JSON
  file, by default; `MemoryStore` for tests; or your own);
- creates invites and their `kith://add` links, and renders them as terminal
  QR codes;
- hands you every browser connection as a `KithStream` with the phone's
  verified identity (`ClientInfo`): serve it with axum directly, without a
  TCP port, or forward it to a local port with `proxy_to_tcp`.

Pre-alpha: the API and the protocol may change.

## Example

An axum app that greets each phone by its id (from
[`examples/axum.rs`](examples/axum.rs); needs the `qr` feature):

```rust,no_run
use std::path::PathBuf;

use axum::extract::ConnectInfo;
use axum::routing::get;
use kith_server::iroh::endpoint::presets;
use kith_server::iroh::{Endpoint, protocol};
use kith_server::{
    ClientInfo, FileStore, InviteOptions, KithServer, cross_site_guard, load_or_create_secret_key,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let state = PathBuf::from("./state");

    // The key is the app's identity, and with it the phone's browser
    // origin: losing it unpairs every phone.
    let key = load_or_create_secret_key(state.join("secret.key"))?;
    let endpoint = Endpoint::builder(presets::N0)
        .secret_key(key)
        .bind()
        .await?;
    let server = KithServer::new(FileStore::open(state.join("store.json"))?);
    let router = server
        .register(protocol::Router::builder(endpoint.clone()))
        .spawn();

    // Waits until phones can reach the endpoint through its relay.
    let invite = server.invite(&endpoint, InviteOptions::default()).await?;
    eprintln!("{}\n{invite}", invite.qr()?);

    // The phone's identity comes with every request, like a cookie: refuse
    // those that other sites' pages made (a page the app shows in a frame).
    let app = axum::Router::new()
        .route("/", get(hello))
        .layer(axum::middleware::from_fn(cross_site_guard));
    axum::serve(
        server.listener().expect("taken once"),
        app.into_make_service_with_connect_info::<ClientInfo>(),
    )
    .with_graceful_shutdown(async { tokio::signal::ctrl_c().await.unwrap_or(()) })
    .await?;
    router.shutdown().await?;
    Ok(())
}

async fn hello(ConnectInfo(client): ConnectInfo<ClientInfo>) -> String {
    format!("Hello, phone {}!\n", client.id)
}
```

Run the examples from a checkout of the repository:

```sh
cargo run -p kith-server --features qr --example axum -- ./state
cargo run -p kith-server --features qr --example proxy -- 127.0.0.1:3000 ./state
cargo run -p kith-server --features qr --example backend -- ./state-backend
```

`proxy` puts an existing local web app behind Kith, as `kith serve` does;
`backend` is a server other apps' pages use (see
[below](#being-another-apps-backend)).

Notes on the API:

- `KithServer::listener()` returns `Some` only the first time: there is one
  listener per server. Until it is taken, and after it is dropped, streams
  are refused.
- `KithServer::invite` waits (up to 30 s) for the endpoint to reach its
  relay, since the default short link only works through it, then stores
  the invite. It returns an error if that doesn't happen. `Invite::qr` and
  `render_qr` return a `Result` too: a link can be too long for a QR code.
- `InviteOptions::default()` is one use, valid for a day
  (`DEFAULT_INVITE_EXPIRY`), short link. `expires_in: None` never expires;
  `link: LinkStyle::Full` adds the endpoint's direct addresses.
- Without a running server (e.g. from a CLI sharing the `FileStore`), use
  `create_invite` and `invite_link`.
- `KithServer::expose(label, addr)` exposes another TCP server (a dev
  server's port, say) at `https://<label>-<endpoint id>.alt`, a site of
  its own, as raw bytes; `unexpose` stops it. Labels are 1 to 10
  characters of `a-z0-9` (`ExposedLabel`). Only the app's own pages can
  frame them; no window shows one as its page. The target gets the
  browser's requests unchanged: `Host` is the `.alt` host (dev servers that
  check it, like Vite's `server.allowedHosts`, need to allow it), and a
  target that refuses framing (`X-Frame-Options`, `frame-ancestors`)
  stays refused. Put `cross_site_guard` in front of your own routes, since
  the exposed pages are in your app's frames. To serve an exposed host
  yourself, `expose(label, ExposeTarget::Listener)`: its streams come to
  your listener with `ClientInfo::exposed` set, and `cross_site_guard`
  lets in only its own pages and your app's.

## Features

| Feature | Default | What |
|---|---|---|
| `axum` | yes | `KithListener` implements `axum::serve::Listener`, with `ClientInfo` as connect info. |
| `qr` | no | `Invite::qr`, `Invite::qr_with` and `render_qr`: links as terminal QR codes. |

The crate re-exports `iroh` and `kith_proto`, so your app can use the exact
versions it was built with.

## State

| What | Where | Notes |
|---|---|---|
| Server secret key | `load_or_create_secret_key(path)` | **The key is the app.** The phone's origin, `https://<endpoint id>.alt`, comes from it, and with it the app's cookies, storage and pairings. Lose or replace it and every phone sees a new, empty app and has to be invited again. The file is created owner-only and never overwritten. Back it up. |
| Allowed phones, invites | your `Store` | `FileStore::open(path)`: one JSON file, owner-only, locked per operation so several processes can share it. Only a hash of each invite token is stored; spent invites are deleted after a week. |

To decide yourself who gets in, pass `Hooks` (`KithServer::with_hooks`):
`authorize` is asked for every connection before the store, and `paired` is
called when a phone redeems an invite, e.g. to link it to a user account.
`KithServer::remove_client` removes a phone and closes its connections;
after changing the store from another process, call
`KithServer::revalidate`.

## Security notes

- `ClientInfo::id` is verified: iroh authenticates the phone's key in the
  handshake, and only allowed phones get streams. It identifies a phone (an
  install of the Kith app), not a person, and is different for every
  server.
- The id comes with every request from that phone, like a cookie. The Kith
  app refuses requests to your app from other apps' pages, but not from
  frames your pages embed (what your server exposes, for one), and other
  clients (such as `kith socks` on a desktop) refuse nothing. **Use
  `cross_site_guard`** (`axum::middleware::from_fn(cross_site_guard)`,
  with `ClientInfo` as connect info): it refuses requests to your app
  unless `Sec-Fetch-Site` says the app's own pages made them, and requests
  to a backend whose `Origin` isn't the calling app's. Checking `Origin` on
  state-changing requests alone misses WebSocket handshakes and other
  `GET`s. Without axum, `cross_site_refusal` is the same check.
- Requests arrive with `Host: <endpoint id>.alt`, or
  `Host: <endpoint id>.<app id>.alt` when your server is another app's
  backend.

## Being another app's backend

A page of another app (`https://<app id>.alt`) reaches your server at
`https://<endpoint id>.<app id>.alt`, once the user adds it to that app.
`ClientInfo::from` says which app, and the phone has a separate identity
(`ClientInfo::id`) for each app it uses your server from. The requests are
cross-origin, so your server answers CORS itself: `kith-server` adds no
headers. [`examples/backend.rs`](examples/backend.rs) allows the calling
app's origin with credentials, answers preflights and refuses
state-changing requests from other origins:

```sh
cargo run -p kith-server --features qr --example backend -- ./state-backend
```

See the repository's [docs](https://github.com/hansihe/kith/tree/main/docs)
for the design, the protocol and a guide for web app authors.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your
option.
