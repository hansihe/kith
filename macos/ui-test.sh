#!/bin/sh
# Runs UI tests of KithUITests against a Debug build in build/ (built as
# needed), as build.sh builds: `ui-test.sh [Class[/test]]`, all of them
# unless named. Settings for the tests go in as TEST_RUNNER_<name>
# variables, which the runner sees as <name>.
set -eu
cd "$(dirname "$0")"
only=${1:+-only-testing:KithUITests/$1}
exec env -i HOME="$HOME" USER="$USER" PATH=/usr/bin:/bin:/usr/sbin:/sbin \
    DEVELOPER_DIR="${KITH_DEVELOPER_DIR:-/Applications/Xcode.app/Contents/Developer}" \
    $(env | grep '^TEST_RUNNER_' || true) \
    xcodebuild -project Kith.xcodeproj -scheme Kith -configuration Debug \
    -destination 'platform=macOS,arch=arm64' -derivedDataPath build -quiet $only test
