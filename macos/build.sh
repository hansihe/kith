#!/bin/sh
# Builds Kith.app from the command line (CI, e2e) into build/: Debug unless
# given another configuration. Clears what a Nix shell sets, which would
# point Xcode at the Nix SDK.
set -eu
cd "$(dirname "$0")"
exec env -i HOME="$HOME" USER="$USER" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    DEVELOPER_DIR="${KITH_DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}" \
    xcodebuild -project Kith.xcodeproj -scheme Kith -configuration "${1:-Debug}" \
    -destination 'platform=macOS,arch=arm64' -derivedDataPath build -quiet build
