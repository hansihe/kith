"""pytest setup for the end-to-end checks: their options, and what the
modes share: the out directory, steps, notes for info.json, the device.

Each test is one section of a mode and may record several steps (`step`):
each is reported as a subtest, and the test fails if any of them does,
but goes on after one. An exception ends the test (not the run); in the
device modes a screenshot and the log are saved as failure-<test>.*."""

import json
from pathlib import Path

import pytest

from kith_e2e import PACKAGE, Device, parse_pref


def pytest_addoption(parser):
    g = parser.getgroup("kith", "Kith end-to-end checks")
    g.addoption("--out", type=Path, default=Path("e2e/out"),
                help="where logs, screenshots and info.json go (a directory per mode)")
    g.addoption("--timeout", type=float, default=240, help="seconds to wait for page results")
    g.addoption("--no-internet", action="store_true", help="skip the example.com direct check")
    g.addoption("--signed-app", type=Path, default=Path(__file__).parent / "signed-app",
                help="the signed test app's files (check 14)")
    g.addoption("--open", dest="transport", action="store_const", const="dumbpipe", default="paired",
                help="put `dumbpipe listen-tcp` endpoints in front of the test app and add"
                     " their bare tickets, instead of pairing with `kith serve`")
    # Desktop.
    g.addoption("--extension", type=Path, help="desktop: the extension's directory")
    g.addoption("--firefox", help="desktop: the Firefox binary")
    g.addoption("--headed", action="store_true", help="desktop: show the browser window")
    g.addoption("--keep-open", action="store_true",
                help="desktop: wait for Enter before closing (implies --headed)")
    g.addoption("--pref", action="append", default=[], type=parse_pref, metavar="NAME=VALUE",
                help="desktop: extra Firefox pref, or one overriding the app's"
                     " (value parsed as JSON if possible)")
    # Device.
    g.addoption("--mac-no-build", action="store_true",
                help="macos: use the Kith.app macos/build.sh built last")
    g.addoption("--serial", help="device: adb serial, if several devices are connected")
    g.addoption("--install", type=Path, metavar="APK", help="device: install this APK first")


@pytest.fixture(scope="session")
def args(request):
    """The options above, as attributes (args.timeout, args.transport...)."""
    return request.config.option


@pytest.fixture(scope="module")
def out(args, request):
    """The module's directory for logs and screenshots (its OUT, plus
    -open with --open)."""
    name = request.module.OUT + ("-open" if args.transport == "dumbpipe" else "")
    path = (args.out / name).resolve()
    path.mkdir(parents=True, exist_ok=True)
    return path


@pytest.fixture(scope="module")
def info(out):
    """Notes a module keeps (timings, connect times, what a page reported),
    written to info.json at its end."""
    notes = {}
    yield notes
    (out / "info.json").write_text(json.dumps(notes, indent=2, default=str))
    print(f"\nLogs, screenshots and info.json in {out}")


class Steps:
    """Records a step's result as a subtest, printed as it happens."""

    def __init__(self, subtests):
        self.subtests = subtests

    def __call__(self, name, ok, detail=""):
        ok = bool(ok)
        print(f"  {'PASS' if ok else 'FAIL'}  {name}  {detail}")
        with self.subtests.test(name):
            if not ok:
                pytest.fail(str(detail) or "failed", pytrace=False)
        return ok


@pytest.fixture
def step(subtests):
    return Steps(subtests)


@pytest.fixture(scope="module")
def dev(args, out):
    """The phone or emulator, with Kith (a debug build) installed."""
    dev = Device(args.serial, out)
    dev.model = dev.adb("shell", "getprop", "ro.product.model").strip()
    if not dev.model:
        pytest.exit("no device (check `adb devices`)", returncode=2)
    if args.install:
        print(f"installing {args.install}")
        dev.adb("install", "-r", str(args.install), timeout=600)
    if "versionName" not in dev.adb("shell", "dumpsys", "package", PACKAGE):
        pytest.exit(f"{PACKAGE} not installed; run `./gradlew installDebug` in android/", returncode=2)
    return dev


@pytest.hookimpl(wrapper=True)
def pytest_runtest_makereport(item, call):
    """Keeps each phase's report on the test, for fixtures that act on a
    failure (item.rep_call)."""
    rep = yield
    setattr(item, f"rep_{rep.when}", rep)
    return rep
