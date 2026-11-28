#!/usr/bin/env bash
# Checks that the release APK is reproducible: builds the unsigned release APK
# of one commit twice, from two clones at different paths, with different
# CARGO_HOMEs and target dirs, and compares the two byte for byte. With
# --against, one of the two is an APK built already (from the checkout
# itself), and only the second clone is built. With --second, only the
# second clone is built, to compare elsewhere (CI builds the two in parallel
# jobs).
#
#   scripts/check-reproducible.sh [<commit>]                  # default HEAD
#   scripts/check-reproducible.sh --against <apk> [<commit>]  # <apk> of <commit>
#   scripts/check-reproducible.sh --second [<commit>]         # just $OUT/b.apk
#
# Needs the Android build tools (the dev shell, `nix develop .#android`, or
# docs/releasing.md's list) and network for the second CARGO_HOME. Only
# committed changes count. Both APKs end up in $OUT (default
# e2e/out/reproducible); if they differ, compare them with
# `nix run nixpkgs#diffoscope -- a.apk b.apk`.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
against= second=
if [ "${1:-}" = --against ]; then
    against=${2:?--against needs an APK}
    shift 2
elif [ "${1:-}" = --second ]; then
    second=1
    shift
fi
commit=$(git -C "$repo" rev-parse --verify "${1:-HEAD}^{commit}")
out=${OUT:-$repo/e2e/out/reproducible}
# Without symlinks (/tmp on macOS): askama's derive can't find its config
# through a non-canonical CARGO_HOME.
work=$(cd "$(mktemp -d "${TMPDIR:-/tmp}/kith-repro.XXXXXX")" && pwd -P)
trap 'rm -rf "$work"' EXIT
# Copied now: it could be in $out.
[ -z "$against" ] || cp "$against" "$work/a.apk"

# Unsigned builds, whatever the caller's environment says.
unset KITH_KEYSTORE KITH_KEYSTORE_PASSWORD KITH_KEY_ALIAS KITH_KEY_PASSWORD
unset CARGO_TARGET_DIR RUSTFLAGS CARGO_ENCODED_RUSTFLAGS

# build NAME CHECKOUT [ENV...]: builds CHECKOUT and copies the APK to $out/NAME.apk.
build() {
    local name=$1 dir=$2
    shift 2
    echo "== $name: $commit in $dir${*:+ ($*)}"
    git clone --quiet --no-checkout "$repo" "$dir"
    git -C "$dir" checkout --quiet --detach "$commit"
    (cd "$dir/android" && env "$@" ./gradlew --quiet assembleRelease)
    cp "$dir/android/app/build/outputs/apk/release/app-release-unsigned.apk" "$out/$name.apk"
}

rm -rf "$out"
mkdir -p "$out"
if [ -n "$against" ]; then
    echo "== a: $against"
    cp "$work/a.apk" "$out/a.apk"
elif [ -z "$second" ]; then
    build a "$work/a/kith"
fi
build b "$work/second/checkout/of/kith" \
    CARGO_HOME="$work/cargo-home" CARGO_TARGET_DIR="$work/target"
[ -z "$second" ] || exit 0

cd "$out"
if command -v sha256sum >/dev/null; then sha256sum a.apk b.apk; else shasum -a 256 a.apk b.apk; fi
if cmp -s a.apk b.apk; then
    echo "reproducible: the two builds are identical"
else
    echo "NOT reproducible: the APKs in $out differ (nix run nixpkgs#diffoscope -- $out/a.apk $out/b.apk)" >&2
    exit 1
fi
