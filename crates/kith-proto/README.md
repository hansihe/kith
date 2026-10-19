# kith-proto

The wire format of [Kith](https://github.com/hansihe/kith)'s paired mode,
shared by the server and the phone: the ALPNs (`kith/0`, `kith-pair/0`),
message framing, the pairing and welcome messages, the stream header, close
codes, invite tokens, `kith://add` links, per-server phone keys, and the
phone-side `pair`, `connect` and `open_stream`.

**To serve an app to Kith phones, you want
[kith-server](https://crates.io/crates/kith-server)**, which builds on this
crate. Use kith-proto directly to write another client, or to parse and
build add links.

The protocol is described in
[docs/protocol.md](https://github.com/hansihe/kith/blob/main/docs/protocol.md).
Pre-alpha: it may still change.

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your
option.
