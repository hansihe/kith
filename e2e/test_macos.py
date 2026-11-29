"""The app checks on macOS: a Debug Kith.app (macos/build.sh), whose agent
hosts the tunnel, against the test app behind two paired `kith serve`.

Debug builds are an app of their own (`com.bukholm.kith.debug`, their own
agent, data and "Kith Debug Apps" folder), so these runs never touch an
installed Kith; each run starts from none of that.

Apps are added by `kith://` links handed to Kith.app, as a browser would;
backends by the debug build's `kith://debug-backend` link. Each app opens
in its generated bundle, given the page's URL; the page posts its checks
to the test app."""

import plistlib
import shutil
import subprocess
import time
from pathlib import Path
from urllib.parse import quote

import pytest

from kith_e2e import Backend

OUT = "macos"
ROOT = Path(__file__).resolve().parent.parent
KITH = ROOT / "macos/build/Build/Products/Debug/Kith.app"
ID = "com.bukholm.kith.debug"
HOME = Path.home()
APPS = HOME / "Applications/Kith Debug Apps"
SUPPORT = HOME / "Library/Application Support" / ID
LSREGISTER = ("/System/Library/Frameworks/CoreServices.framework/Frameworks/"
              "LaunchServices.framework/Support/lsregister")


def sh(*args, check=True):
    return subprocess.run(args, capture_output=True, text=True, check=check)


def kill(pattern):
    sh("/usr/bin/pkill", "-f", pattern, check=False)


def reset():
    """No debug Kith running, and none of its data or bundles."""
    kill(f"{APPS}/")
    kill(f"{KITH}/Contents/MacOS/")
    # The agent, unloaded: Kith.app sets it up again.
    uid = sh("/usr/bin/id", "-u").stdout.strip()
    sh("/bin/launchctl", "bootout", f"gui/{uid}/{ID}.agent", check=False)
    (HOME / f"Library/LaunchAgents/{ID}.agent.plist").unlink(missing_ok=True)
    sh("/usr/bin/defaults", "delete", ID, check=False)
    for app in APPS.glob("*.app") if APPS.exists() else []:
        sh(LSREGISTER, "-u", str(app), check=False)
    shutil.rmtree(APPS, ignore_errors=True)
    shutil.rmtree(SUPPORT, ignore_errors=True)
    for place in ["WebKit", "HTTPStorages", "Caches", "Saved Application State", "Preferences"]:
        for p in (HOME / "Library" / place).glob(f"{ID}.app.*"):
            shutil.rmtree(p) if p.is_dir() else p.unlink()


def bundles():
    """Generated bundles by app host."""
    found = {}
    for app in APPS.glob("*.app") if APPS.exists() else []:
        try:
            with open(app / "Contents/Info.plist", "rb") as f:
                found[plistlib.load(f)["KithAppHost"]] = app
        except (OSError, KeyError, plistlib.InvalidFileException):
            pass
    return found


def wait_for(what, check, timeout=60):
    deadline = time.time() + timeout
    while time.time() < deadline:
        if value := check():
            return value
        time.sleep(0.5)
    raise TimeoutError(what)


def hand_to_kith(link):
    sh("/usr/bin/open", "-a", str(KITH), link)


@pytest.fixture(scope="module")
def kith(args, out):
    if not args.mac_no_build:
        build = sh(str(ROOT / "macos/build.sh"), check=False)
        (out / "build.log").write_text(build.stdout + build.stderr)
        if build.returncode:
            pytest.exit(f"macos/build.sh failed (see {out / 'build.log'})", returncode=2)
    reset()
    sh("/usr/bin/open", str(KITH))
    yield KITH
    if not args.keep_open:
        kill(f"{APPS}/")
        kill(f"{KITH}/Contents/MacOS/Kith")
    log = sh("/usr/bin/log", "show", "--last", "10m", "--info", "--style", "compact", "--predicate",
             'subsystem == "com.bukholm.kith"', check=False).stdout
    (out / "kith.log").write_text(log)


@pytest.fixture(scope="module")
def backend(args, out, kith):
    with Backend(out, transport=args.transport, signed_app=args.signed_app) as backend:
        yield backend


@pytest.fixture(scope="module")
def added(backend):
    """The apps and their backends, added through Kith.app: their bundles
    by host (those that appeared)."""
    for link in backend.page_links.split():
        hand_to_kith(link)
    try:
        wait_for("app bundles", lambda: all(h in bundles() for h in backend.page_hosts), timeout=120)
    except TimeoutError:
        return bundles()
    extra = backend.backend_extra.split()
    for app, link in zip(extra[::2], extra[1::2]):
        hand_to_kith(f"kith://debug-backend?app={quote(app, safe='')}&link={quote(link, safe='')}")
    # Nothing to watch from here for those: the pages check their backends.
    time.sleep(3)
    return bundles()


def open_page(backend, bundle, url, timeout=240):
    """Opens `url` in the app `bundle` and returns the page's results. The
    window opens behind whatever has focus: a debug build's page then runs
    unthrottled when told so."""
    sh("/usr/bin/open", "--env", "KITH_TEST_UNTHROTTLED=1", "-a", str(bundle), url)
    deadline = time.time() + timeout
    while time.time() < deadline:
        latest = backend.latest_results()
        if latest and latest["url"] == url:
            return latest
        time.sleep(1)
    return None


# Known gaps on macOS (WebKit): reported, but not failures. One that starts
# passing fails, so this list stays true.
KNOWN = {
    "12 fetch beside 10 open streams":
        "WebKit allows 6 connections per host over HTTP/1.1, and has no setting for it",
}


def page_steps(step, page, name):
    if not page:
        step(name, False, "page never reported results")
        return
    for c in page["checks"]:
        detail = c.get("detail", "")
        if c["name"] in KNOWN:
            ok = not c["ok"]
            detail = f"known gap: {KNOWN[c['name']]} ({detail})" if ok else "passes now: drop it from KNOWN"
            step(c["name"], ok, detail)
        else:
            step(c["name"], c["ok"], detail)


def test_agent_loaded(kith, step):
    """Kith.app sets up its agent with launchd on start."""
    service = f"gui/{sh('/usr/bin/id', '-u').stdout.strip()}/{ID}.agent"
    try:
        wait_for("agent", lambda: sh("/bin/launchctl", "print", service, check=False).returncode == 0, timeout=20)
        step("agent loaded in launchd", True, service)
    except TimeoutError:
        step("agent loaded in launchd", False, f"no {service}")


def test_apps_added(backend, added, step):
    for host in backend.page_hosts:
        step(f"bundle for {host[:8]}…", host in added, added[host].name if host in added else "none")


def test_page_checks(backend, added, step, info):
    if backend.app_host not in added:
        pytest.skip("no bundle")
    page = open_page(backend, added[backend.app_host], backend.page_url)
    if page:
        print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
        info["userAgent"] = page["userAgent"]
    page_steps(step, page, "page checks")


def test_signed_app(backend, added, step):
    """14. A signed app, served by the agent's tunnel from verified files."""
    if backend.signed_host not in added:
        pytest.skip("no bundle")
    page = open_page(backend, added[backend.signed_host], backend.signed_page_url)
    page_steps(step, page, "14 signed app")
