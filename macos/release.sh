#!/usr/bin/env bash
# Builds a release of the Mac app: Kith.app, Release, at version X.Y.Z,
# signed with the self-signed identity (macos/new-signing-identity.sh) by
# rcodesign, which takes the key from the file: nothing goes into a
# keychain, and macOS needn't trust the certificate. Zipped as
# <out>/kith-X.Y.Z-mac.zip.
#
#   nix develop .#mac-release -c macos/release.sh 1.2.3 [out]
#
# KITH_MAC_APP, if set, is a Kith.app built already (Release, at that
# version; the release workflow builds in a job without the key), signed
# here instead of building one.
#
# The identity: KITH_MAC_P12 (a path) or KITH_MAC_P12_BASE64, and
# KITH_MAC_P12_PASSWORD (asked for in a terminal). KITH_MAC_CERT_SHA1, if set, is the certificate
# it must be (lowercase hex), to catch a wrong file.
#
# Not notarized: a downloaded copy is stopped by Gatekeeper until the user
# allows it (docs/releasing.md).
set -euo pipefail
version=${1:?usage: macos/release.sh <version> [out dir]}
out=${2:-dist}
# Paths as given, from here on in the repository.
absolute() { [ -z "$1" ] || { mkdir -p "$(dirname "$1")" && echo "$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"; }; }
out=$(absolute "$out")
KITH_MAC_P12=$(absolute "${KITH_MAC_P12:-}")
KITH_MAC_APP=$(absolute "${KITH_MAC_APP:-}")
cd "$(dirname "$0")/.."
if [ -z "${KITH_MAC_P12_PASSWORD:-}" ] && [ -t 0 ]; then
  read -rsp "Password of the signing identity: " KITH_MAC_P12_PASSWORD && echo
fi
: "${KITH_MAC_P12_PASSWORD:?set KITH_MAC_P12_PASSWORD}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
umask 077
p12=${KITH_MAC_P12:-}
if [ -z "$p12" ]; then
  : "${KITH_MAC_P12_BASE64:?set KITH_MAC_P12 or KITH_MAC_P12_BASE64}"
  p12=$work/id.p12
  printf '%s' "$KITH_MAC_P12_BASE64" | base64 -d > "$p12"
fi
printf '%s' "$KITH_MAC_P12_PASSWORD" > "$work/password"
umask 022

built=${KITH_MAC_APP:-}
if [ -z "$built" ]; then
  macos/build.sh Release MARKETING_VERSION="$version" CURRENT_PROJECT_VERSION="$version"
  built=macos/build/Build/Products/Release/Kith.app
fi
shipped=$(/usr/libexec/PlistBuddy -c "Print CFBundleShortVersionString" "$built/Contents/Info.plist")
if [ "$shipped" != "$version" ]; then
  echo "$built is version $shipped, not $version" >&2
  exit 1
fi
app=$work/Kith.app
ditto "$built" "$app"

rcodesign sign --p12-file "$p12" --p12-password-file "$work/password" "$app"
/usr/bin/codesign --verify --deep --strict "$app"
requirement=$(/usr/bin/codesign -d -r- "$app" 2>&1 | sed -n 's/^designated => //p')
echo "designated requirement: $requirement"
case $requirement in
  *'certificate root = H"'*) ;;
  *) echo "not signed with a certificate" >&2; exit 1 ;;
esac
if [ -n "${KITH_MAC_CERT_SHA1:-}" ] && [[ $requirement != *"H\"$KITH_MAC_CERT_SHA1\""* ]]; then
  echo "signed with another certificate than $KITH_MAC_CERT_SHA1" >&2
  exit 1
fi

mkdir -p "$out"
zip=$out/kith-$version-mac.zip
rm -f "$zip"
ditto -c -k --keepParent "$app" "$zip"
echo "Wrote $zip"
