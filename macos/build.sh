#!/bin/sh
# Builds Kith.app from the command line (CI, e2e) into build/: Debug unless
# given another configuration; build settings may follow it
# (`build.sh Release MARKETING_VERSION=1.2.3`). Clears what a Nix shell
# sets, which would point Xcode at the Nix SDK.
set -eu
cd "$(dirname "$0")"
config=${1:-Debug}
[ $# -gt 0 ] && shift
exec env -i HOME="$HOME" USER="$USER" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    DEVELOPER_DIR="${KITH_DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}" \
    xcodebuild -project Kith.xcodeproj -scheme Kith -configuration "$config" \
    -destination 'platform=macOS,arch=arm64' -derivedDataPath build -quiet build "$@"
