#!/usr/bin/env bash
# e2e/check.py with `kith` and `testapp` from cargo's incremental build
# (target/release), for a quick loop after a change: seconds to rebuild
# instead of the minutes `nix run .#desktop-check` / `.#device-check` take
# to build them from scratch. Run it in the dev shell, which has the rest
# (Python with selenium, geckodriver, dumbpipe, adb, $FIREFOX):
#
#   nix develop -c e2e/run.sh desktop
#   nix develop -c e2e/run.sh device --ui
#   nix develop -c e2e/run.sh macos      # builds macos/ with Xcode first
#
# The arguments are check.py's: the mode, then its options.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
mode=${1:?usage: e2e/run.sh desktop|device|macos [check.py options]}
shift

cargo build --release --locked --manifest-path "$root/Cargo.toml" -p tunnel-cli -p testapp
export PATH="$root/target/release:$PATH"

args=(--signed-app "$root/e2e/signed-app")
if [ "$mode" = desktop ]; then
  args+=(--extension "$root/extension" --firefox "${FIREFOX:?set FIREFOX, or run this in the dev shell}")
fi
exec python3 -I "$root/e2e/check.py" "$mode" "${args[@]}" "$@"
