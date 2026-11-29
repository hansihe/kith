"""End-to-end checks, run by pytest.

Every mode starts the test app on this machine with two server endpoints in
front of it (one per origin) that a SOCKS proxy reaches over iroh, so the
hosts are <endpoint id>.alt. By default they are `kith serve` in Kith's
paired mode: each makes an invite and the proxy pairs through its
kith://add link. With --open they are `dumbpipe listen-tcp`, added by their
bare tickets.

  desktop            test_desktop.py: the check page in desktop Firefox,
                     with `kith socks` here as the proxy.
  device             test_device.py: the check page in the installed app
                     (GeckoView) on a phone or the emulator.
  device --ui        test_ui.py: the app's own screens.
  device --network   test_network.py: connection status under network
                     trouble.
  macos              test_macos.py: the check page in a Debug Kith.app's
                     app windows (WebKit), the agent hosting the tunnel.

Run through the flake so every tool is pinned (or e2e/run.sh in the dev
shell, with kith from cargo's build):

    nix run .#desktop-check -- [--open] [--headed] [--pref name=value ...]
    nix run .#device-check  -- [--open] [--serial SERIAL]
    nix run .#device-check  -- --ui [-k dialogs]
    nix run .#device-check  -- --network

Everything after the mode is pytest's: the checks' own options (see
conftest.py, or `--help`) and pytest's, such as `-k` to pick tests, `-x`
to stop at the first failure and `--junitxml`. What each mode covers, and
how to run the emulator: docs/testing.md.
"""

import sys
from pathlib import Path

import pytest

HERE = Path(__file__).resolve().parent
MODULES = {"desktop": "test_desktop.py", "device": "test_device.py", "macos": "test_macos.py",
           "--ui": "test_ui.py", "--network": "test_network.py"}


def main(argv):
    if not argv or argv[0] not in ("desktop", "device", "macos"):
        print(__doc__, file=sys.stderr)
        return 2
    # Steps print as they happen, also into a log file.
    sys.stdout.reconfigure(line_buffering=True)
    mode, rest = argv[0], list(argv[1:])
    module = MODULES[mode]
    if mode == "device":
        for flag in ("--ui", "--network"):
            if flag in rest:
                rest.remove(flag)
                module = MODULES[flag]
    return pytest.main([str(HERE / module), "-c", str(HERE / "pytest.ini"), "--rootdir", str(HERE), *rest])


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
