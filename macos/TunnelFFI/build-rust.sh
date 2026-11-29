#!/bin/sh
# Xcode build phase of TunnelFFI: builds tunnel-ffi as a static library for
# the architectures being built, and generates its Swift bindings (the
# Android build's cargoNdk and uniffiBindgen tasks). Into Generated/:
# libtunnel_ffi.a, tunnel_ffi.swift, and the C module tunnel_ffiFFI.
#
# Cargo comes from rustup (rust-toolchain.toml picks the toolchain), in a
# target dir of its own, so builds in the Nix shell don't invalidate it.
set -eu

REPO="$(cd "$SRCROOT/.." && pwd)"
OUT="$SRCROOT/TunnelFFI/Generated"
mkdir -p "$OUT"

# Xcode's script environment has a short PATH; also keep anything a Nix
# shell left from reaching cargo's C compilers.
export PATH="$HOME/.cargo/bin:/etc/profiles/per-user/$USER/bin:/run/current-system/sw/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
unset NIX_CFLAGS_COMPILE NIX_LDFLAGS NIX_CC NIX_BINTOOLS CC CXX LD AR RUSTC RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
command -v cargo >/dev/null || { echo "error: no cargo (install rustup)"; exit 1; }
export CARGO_TARGET_DIR="$REPO/target/xcode"
cd "$REPO"

# Panic locations and the like hold source paths: fixed names instead, as
# in the Android build.
CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTFLAGS="--remap-path-prefix=$REPO=/kith --remap-path-prefix=$CARGO_HOME=/cargo"

libs=""
for arch in $ARCHS; do
    case "$arch" in
        arm64) target=aarch64-apple-darwin ;;
        x86_64) target=x86_64-apple-darwin ;;
        *) echo "error: no Rust target for $arch"; exit 1 ;;
    esac
    rustup target list --installed 2>/dev/null | grep -qx "$target" || {
        echo "error: rustup target add $target"
        exit 1
    }
    cargo rustc -q -p tunnel-ffi --lib --release --target "$target" --crate-type staticlib
    libs="$libs $CARGO_TARGET_DIR/$target/release/libtunnel_ffi.a"
done
# shellcheck disable=SC2086
lipo -create $libs -output "$OUT/libtunnel_ffi.a.new"
if cmp -s "$OUT/libtunnel_ffi.a.new" "$OUT/libtunnel_ffi.a" && [ -f "$OUT/tunnel_ffi.swift" ]; then
    rm "$OUT/libtunnel_ffi.a.new"
    exit 0
fi
mv "$OUT/libtunnel_ffi.a.new" "$OUT/libtunnel_ffi.a"

first=$(echo $libs | cut -d' ' -f1)
rm -rf "$OUT/bindings"
cargo run -q -p uniffi-bindgen -- generate --library "$first" --language swift --out-dir "$OUT/bindings"
mv "$OUT/bindings/tunnel_ffi.swift" "$OUT/tunnel_ffi.swift"
mv "$OUT/bindings/tunnel_ffiFFI.h" "$OUT/tunnel_ffiFFI.h"
# Swift finds a C module by module.modulemap in its include paths.
mv "$OUT/bindings/tunnel_ffiFFI.modulemap" "$OUT/module.modulemap"
rm -rf "$OUT/bindings"
