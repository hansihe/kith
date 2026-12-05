# Protocol

The wire format of Kith's paired mode, implemented in
[`crates/kith-proto`](../crates/kith-proto). Pre-alpha: the ALPNs, the link
format and the messages may still change. Incompatible changes will get new
ALPNs (`kith/1`); compatible ones add JSON fields.

Both sides are iroh endpoints (QUIC with TLS 1.3, authenticated by each
endpoint's Ed25519 key). Every connection is end-to-end encrypted, whether
it goes direct or through a relay.

## ALPNs

| ALPN | Use |
|---|---|
| `kith-pair/0` | Redeeming an invite: one bi stream, then the connection closes. |
| `kith/0` | Normal traffic from allowed phones: one long-lived connection per app, a bi stream per browser connection. |
| `DUMBPIPEV0` | Open mode: `dumbpipe listen-tcp`'s protocol. Not Kith's; the phone speaks it as a client. |
| `kith-share/0` | A signed app's files, from the computer sharing it (`kith share`): HTTP/1.1 on each bi stream. |

Pairing has its own ALPN so `kith/0` never deals with phones that aren't
allowed yet.

## Framing

Control messages are JSON objects, each in a frame: a `u16` big-endian
length, then that many bytes of JSON (at most 16 KiB). Anything that isn't a
JSON object is a protocol error. Unknown fields are ignored, so either side
can add fields without a new ALPN.

## Pairing (`kith-pair/0`)

1. The phone connects from its per-server endpoint (see
   [Phone keys](#phone-keys)) and opens a bi stream.
2. Phone → server: `PairRequest`, `{"token": "<26 base32 chars>"}`. The
   server allows 10 s for it.
3. The server asks the app's hooks, then redeems the token in one atomic
   step: the invite must exist, not be expired and have uses left; one use
   is consumed and the phone's endpoint id is added to the allowed list with
   the invite's label. A phone that is already allowed succeeds without
   using up a use (e.g. it retried after losing the reply).
4. Server → phone: `PairResponse`, `{"status":"ok"}` or
   `{"status":"error","reason":"unknown"|"expired"|"used_up"|"denied"}`.
   `denied` means the app's hooks refused the phone; the invite isn't used.
5. The phone closes the connection (code 0). The server waits up to 10 s
   for that, so its reply isn't lost.

## Normal traffic (`kith/0`)

1. The phone connects. If it isn't allowed, the server closes the
   connection with code 1 (`NOT_PAIRED`); the phone shows "not paired" and
   doesn't retry for a while.
2. Otherwise the server opens a uni stream and sends `Welcome`,
   `{"version": 0}`. The phone treats the connection as ready only once
   this arrives (within 10 s), which costs one round trip per connection,
   not per request.
3. Each browser TCP connection is one bi stream. The phone sends a
   `StreamHeader` frame, then raw bytes flow in both directions until each
   side finishes its half. The server allows 10 s for the header. The
   header is `{}` for an app's own server, and `{"from": "<app id>"}` when
   the server is a backend of that app (see [Hostnames](#hostnames)); a
   `from` that isn't an endpoint id in z-base-32 is a protocol error.
   `{"exposed": "<label>"}` is for what the server exposes
   ([Exposed hosts](#exposed-hosts)).
4. A stream the server can't hand to the app is reset with code 4. An
   app that drops a stream without finishing it resets it (code 0), so the
   browser sees an aborted connection rather than a clean end.

### Close and reset codes

| Code | Name | Meaning |
|---|---|---|
| 0 | `OK` | Normal close |
| 1 | `NOT_PAIRED` | Connection from a phone that isn't (or is no longer) on the allowed list |
| 2 | `PROTOCOL_ERROR` | Malformed or oversized frame, missing header, or a timeout |
| 3 | `SERVER_ERROR` | The server failed internally (e.g. its store); retrying later may work |
| 4 | `UNAVAILABLE` | Stream-level: nothing on the server takes streams (no listener) |

## Open mode (`DUMBPIPEV0`)

dumbpipe's `listen-tcp` accepts one bi stream per connection and forwards it
to a TCP port. The dialling side writes `hello` (5 bytes) at the start of
each stream, since QUIC only announces a stream once data is sent on it.
So each browser TCP connection costs a new QUIC connection; browsers keep
connections alive, so a page load uses only a few.

## Add links

```
kith://add?ticket=<endpoint ticket>[&invite=<token>]
```

- `ticket` is an iroh endpoint ticket (`iroh-tickets`): the server's
  endpoint id plus address hints. By default only the relay URL; with
  `--full` (`LinkStyle::Full`) also its direct addresses.
- `invite` is the token: 16 random bytes as 26 characters of lowercase
  base32 without padding. The server stores only its BLAKE3 hash.
- Parameters may come in any order; unknown ones are ignored. Parsing also
  accepts a bare endpoint ticket (e.g. from `dumbpipe`).
- Nothing needs percent-encoding: tickets and tokens are lowercase base32.

Without an invite, the phone offers `kith/0` and `DUMBPIPEV0` in one
connection attempt and remembers which the server picked.

A signed app's link names its publisher key and where its files are:

```
kith://add?app=<publisher key, z-base-32 (or hex)>&src=<base URL, percent-encoded>
```

`src` is an `https://` URL (or `http://` on a loopback host), without
query or fragment; a missing trailing `/` is added. The manifest is
`<src>kith.manifest`.

An app shared from a computer ([below](#shared-apps-kith-share0)) has
the install secret instead of `src` (never both):

```
kith://add?app=<publisher key>&share=<install secret>
```

Without `src` or `share`, `kith://add?app=<key>` names a signed app
installed from a bundle (below): the phone saves it that way, and it only
adds an app whose files are on the phone already.

## Signed app manifests

`kith.manifest` is one header line, then a JSON body:

```
kith-manifest-v1 <publisher key, z-base-32> <signature, base64url without padding>
{"version": 42, "fallback": "/index.html", "files": {"/index.html": {"sha256": "<hex>"}}}
```

The signature is Ed25519 (strict verification) by the publisher key over
`"kith-manifest-v1\0" || body`, the body being every byte after the first
`\n`. The header is checked and the signature verified before the JSON is
parsed. Unknown JSON fields are ignored. Why it looks like this is in
[design.md](design.md#the-manifest).

| Field | |
|---|---|
| `version` | required, an unsigned integer; a phone accepts only a higher one than it has |
| `files` | required: each path the app serves, with `{"sha256": "<hex>"}` |
| `fallback` | optional: a listed path, served for navigations to unlisted paths |
| `source` | optional: where updates come from, a base URL with the rules of a link's `src` |
| `bundle` | optional: a file name (no `/`): the source has the app as that `.kith` file next to `kith.manifest`, rather than each file at `<source><path>` |

- **Paths** are absolute and decoded (`/a b.txt`), without empty, `.` or
  `..` segments, `\`, `?`, `#` or control characters. `/kith.manifest` is
  reserved.
- **Limits**: at most 20,000 files and 4 MiB of manifest; each file at most
  256 MiB; a bundle fetched from a source at most 1 GiB. There is no limit
  on an app's total size ([design.md](design.md#sizes)).
- A bundle fetched from a source must hold the very manifest the source
  served, byte for byte.

## Signed app bundles

A `.kith` file is a zip archive (stored or deflated entries) with
`kith.manifest` at its root and every file the manifest lists at its path
without the leading `/`. Other entries are ignored. Each file is checked
against the manifest's hash as it is extracted, and stored by hash: entry
names are never used as file system paths. `kith bundle` writes the
manifest first, then the files in the manifest's order, with no
timestamps, so the same directory gives the same bytes.

## Shared apps (`kith-share/0`)

`kith share` serves a signed app from the computer it runs on. Its
endpoint's key is the publisher key, so a phone dials the app's id (found
by address lookup) with `kith-share/0`.

- **HTTP/1.1 on each bi stream**, without TLS (iroh authenticates and
  encrypts). Requests as to an https directory source: `GET
  /kith.manifest` (with `ETag`, and `304` for a matching `If-None-Match`),
  then `GET <path>` for each listed file, percent-encoded. Unlisted paths
  are `404`; a file whose bytes no longer match the manifest (changed
  since signing) is `409`.
- **Every request carries the install secret**: `Authorization: Bearer
  <secret>`, compared in constant time; without it, or with another,
  `403`. The secret is 16 random bytes as 26 characters of lowercase base32
  without padding, like an invite token.
- **`POST /done`** with `{"version": N}` (JSON) after the phone installed
  or staged version `N`: `204`. The computer only learns that a device has
  it, not which.

## Hostnames

An app's host is `<endpoint id in z-base-32>.alt` (52 characters, then
`.alt`). The endpoint id is the server's public key, so the host, and with
it the browser origin, is derived from the server's secret key. A signed
app's host is its publisher key's, the same way.

A server that an app's pages use as a backend is at
`<backend id>.<app id>.alt`: another origin, the same site. The same server
used by two apps has two hosts. `<id>.<id>.alt` (the same id twice) isn't
a host. See [design.md](design.md#apps-and-origins).

### Exposed hosts

`<label>-<app id>.alt` is what an iroh app's server exposes as `label`: 1
to 10 characters of `a-z0-9`, so the whole is one DNS label of at most 63
characters. Ids contain no hyphen: the last 52 characters before `.alt`
are the app's id. The phone's windows don't load these yet
([design.md](design.md#exposed-hosts-planned)).

- `Welcome` is `{"version": 0, "exposes": true}` from a server that
  handles exposed hosts (every `kith-server` since they exist). Without
  it the phone refuses the app's exposed hosts, since a server that
  ignores the field below would serve the app itself there. Open-mode
  servers have none.
- A stream for an exposed host goes over the app's connection, with
  `{"exposed": "<label>"}` as its `StreamHeader` (never together with
  `from`: a protocol error). A label that isn't 1 to 10 characters of
  `a-z0-9` is a protocol error too; one the server doesn't expose resets
  the stream with code 4.

## Phone keys

The phone has one 32-byte master secret. Its key for a server is

```
derive_key("kith client key v0", master || server_endpoint_id)
```

with BLAKE3's key derivation, used as the Ed25519 secret key of the phone's
endpoint for that server. Its key for a server used as a backend of
another app is

```
derive_key("kith backend key v0", master || app_endpoint_id || backend_endpoint_id)
```

Servers can't link one phone's identities to each other, and a backend
can't link the phone's identities across the apps that use it; changing a
context string would unpair every phone it derives keys for.
