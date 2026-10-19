#!/usr/bin/env bash
# Regenerates the app's licence notices, android/app/src/main/assets/licenses/
# (shown under About Kith → Open source licences): the Rust crates compiled
# into libtunnel_ffi.so for the app's Android targets and the Rust standard
# library, the release build's Maven dependencies and what they bundle, and
# Kith's own licence. Run it when dependencies change and commit the result;
# CI fails if the committed notices are out of date.
#
#   nix develop .#licenses -c scripts/update-licenses.sh
#
# Needs what the app's build needs (docs/releasing.md), plus cargo-about,
# python3 and the SPDX licence texts in $SPDX_LICENSE_TEXTS (a directory of
# <id>.txt): the flake's licenses and default shells have them. Network only
# to download crates and POMs that aren't there yet. The inputs besides the
# lock files are in scripts/licenses/.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
: "${SPDX_LICENSE_TEXTS:?not set: run in the dev shell (nix develop .#licenses)}"
work=$(mktemp -d "${TMPDIR:-/tmp}/kith-licenses.XXXXXX")
trap 'rm -rf "$work"' EXIT
config=$repo/scripts/licenses/about.toml
cd "$repo"

# The crates in the library: normal dependencies of tunnel-ffi for each ABI,
# with the build's features. Not build scripts, proc macros or dev
# dependencies, which don't end up in it.
cargo fetch --locked --quiet
for target in aarch64-linux-android x86_64-linux-android; do
    cargo tree --frozen -p tunnel-ffi --target "$target" -e normal,no-proc-macro \
        --prefix none --format '{p}'
done | sed 's/ (\*)$//' | sort -u >"$work/crates.txt"
# Their licence files (cargo-about over a superset of them). --frozen: only
# the files in the crates, nothing fetched (clearlydefined.io, git repos), so
# the output only depends on Cargo.lock.
cargo about generate --frozen --fail --format json -c "$config" \
    -m crates/tunnel-ffi/Cargo.toml -o "$work/crates.json"

# The standard library is built into the library too: its crates, from the
# toolchain's rust-src (rust-toolchain.toml), which vendors its dependencies.
# RUSTC_BOOTSTRAP: std's manifests use unstable Cargo features.
rustc_version=$(rustc --version | cut -d' ' -f2)
library=$(rustc --print sysroot)/lib/rustlib/src/rust/library
(cd "$library" && RUSTC_BOOTSTRAP=1 cargo about generate --frozen --fail --format json \
    -c "$config" -m std/Cargo.toml --features "backtrace panic-unwind" -o "$work/std.json")

# The Maven dependencies, with their POMs.
(cd android && ./gradlew --quiet :app:licenseReport)

# -X utf8: the texts are UTF-8, whatever the locale.
python3 -I -X utf8 scripts/licenses/generate.py \
    --crates "$work/crates.txt" --crates-json "$work/crates.json" \
    --std-json "$work/std.json" --std-dir "$library" --rustc-version "$rustc_version" \
    --maven android/app/build/licenses/maven.json \
    --spdx "$SPDX_LICENSE_TEXTS" --repo "$repo" \
    --out android/app/src/main/assets/licenses
