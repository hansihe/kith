"""The app checks on macOS: a Debug Kith.app (macos/build.sh), whose agent
hosts the tunnel, against the test app behind two paired `kith serve`.

Debug builds are an app of their own (`com.bukholm.kith.debug`, their own
agent, data and "Kith Debug Apps" folder), so these runs never touch an
installed Kith; each run starts from none of that.

Apps are added by `kith://` links handed to Kith.app, as a browser would;
backends by the debug build's `kith://debug-backend` link. Each app opens
in its generated bundle, given the page's URL; the page posts its checks
to the test app."""

import json
import plistlib
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.parse import quote

import pytest

from kith_e2e import Backend, testapp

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
        shutil.rmtree(CONTROL, ignore_errors=True)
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


# Where app windows listen for test control (KithWindow/TestControl.swift),
# short enough for a socket path.
CONTROL = Path(tempfile.mkdtemp(prefix="kith-"))


def open_in(bundle, url):
    """Opens `url` in the app `bundle`. The window opens behind whatever
    has focus: a debug build's page then runs unthrottled when told so.
    Its test control listens in CONTROL."""
    sh("/usr/bin/open", "--env", "KITH_TEST_UNTHROTTLED=1", "--env", f"KITH_TEST_CONTROL={CONTROL}",
       "-a", str(bundle), url)


def control(host, op, timeout=30, **request):
    """One request to the test control of `host`'s window (waiting up to
    `timeout` for the window to listen); its answer."""
    path = CONTROL / f"{host[:16]}.sock"
    deadline = time.time() + timeout
    while True:
        try:
            with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
                s.connect(str(path))
                s.sendall(json.dumps({"op": op, **request}).encode() + b"\n")
                answer = b""
                while not answer.endswith(b"\n"):
                    chunk = s.recv(65536)
                    if not chunk:
                        break
                    answer += chunk
                return json.loads(answer)
        except (FileNotFoundError, ConnectionRefusedError):
            if time.time() > deadline:
                raise TimeoutError(f"{host}'s window has no test control")
            time.sleep(0.5)


def wait_control(host, what, check, op, timeout=30, **request):
    """Asks `host`'s window `op` until `check(answer)` holds; the answer,
    or TimeoutError(what)."""
    def once():
        answer = control(host, op, **request)
        return answer if check(answer) else None

    return wait_for(what, once, timeout)


def open_page(backend, bundle, url, timeout=240):
    """Opens `url` in the app `bundle` and returns the page's results."""
    open_in(bundle, url)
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


def test_kith_live(backend, added, step):
    """window.kith kept current: the app's server killed and started again
    gives the page `offline`, then `online` on a new connection, with a
    `change` for each state (recorded by /poll, as on Android)."""
    host = backend.app_host
    if host not in added:
        pytest.skip("no bundle")

    def report(done, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            got = [r for r in testapp(backend, "/reports/kith") if r.get("host") == host]
            if got and done(got[-1]["log"]):
                return got[-1]["log"]
            time.sleep(1)
        return None

    testapp(backend, "/reports/kith", method="DELETE")
    open_in(added[host], f"https://{host}/poll")
    loaded = report(lambda log: log, 60)
    first = loaded[0] if loaded else {}
    step("window.kith at load: connected, with a path",
         first.get("kith") and first.get("state") == "connected" and first.get("path") in ("direct", "relay")
         and isinstance(first.get("generation"), int) and first["generation"] >= 1, str(first))
    if not loaded:
        return
    backend.kill_kith_server("app")
    down = report(lambda log: any(e["event"] == "offline" for e in log), 60)
    backend.run_kith_server("app")
    log = report(lambda log: any(e["event"] == "online" for e in log), 90) or down or loaded
    events = [e["event"] for e in log]
    changes = [e["state"] for e in log if e["event"] == "change"]
    final = log[-1]
    offline_at = events.index("offline") if "offline" in events else None
    online_at = events.index("online") if "online" in events else None
    step("window.kith: offline, then online on a new connection, change for each",
         offline_at is not None and online_at is not None and offline_at < online_at
         and log[online_at]["state"] == "connected" and "unreachable" in changes and changes[-1] == "connected"
         and final.get("generation", 0) > first.get("generation", 0),
         f"events {' '.join(events)}; states at change: {' '.join(changes)}; "
         f"generation {first.get('generation')} -> {final.get('generation')}")



def test_backend_request(args, backend, added, step):
    """kith.addBackend: a page of the other app asks to add the app's
    server (a fresh invite) as its backend, and the sheet is answered
    through the window's test control. "Don't Allow" gives the page null;
    "Allow", named, the backend, listed. A second request while one waits
    is refused, and Allow is off for a moment after the sheet appears."""
    host = backend.other_host
    if host not in added:
        pytest.skip("no bundle")
    if args.transport != "paired":
        pytest.skip("needs an invite (paired transport)")
    testapp(backend, "/reports/addbackend", method="DELETE")
    link = backend.invite("app")
    open_in(added[host], f"https://{host}/add-backend?link={quote(link, safe='')}")
    status = "return document.getElementById('status')?.textContent ?? null"

    def ask(n):
        """Clicks the page's Ask (the n-th time), and waits for the sheet."""
        control(host, "front")
        control(host, "js", script="document.getElementById('ask').click()")
        return wait_control(host, f"sheet {n}", lambda a: a.get("found"), "find", id="backend_request_deny",
                            timeout=20)

    def answered(n, timeout):
        wait_control(host, f"answer {n}", lambda a: a.get("value") == f"answered {n}", "js", script=status,
                     timeout=timeout)

    try:
        wait_control(host, "the page", lambda a: a.get("value") == "asked 0", "js", script=status, timeout=60)
        ask(1)
        early = control(host, "click", id="backend_request_allow")
        control(host, "click", id="backend_request_deny")
        answered(1, 20)
        ask(2)
        control(host, "set", id="backend_request_name", value="Extra")
        wait_control(host, "Allow enabled", lambda a: a.get("enabled"), "find", id="backend_request_allow",
                     timeout=5)
        clicked = control(host, "click", id="backend_request_allow")
        answered(2, 90)
        failed = None if clicked.get("ok") else f"Allow: {clicked}"
    except TimeoutError as e:
        failed, early = f"timed out waiting for {e}", {}
    step("the sheet, answered no and then yes", failed is None, failed or "")
    step("Allow off at first", early.get("error") == "disabled", json.dumps(early))
    answers = {a["click"]: a for a in testapp(backend, "/reports/addbackend")}

    no = answers.get(1, {})
    step("no: null, and a second request at once refused",
         no.get("first") == {"value": None} and "another request" in no.get("second", {}).get("error", ""),
         json.dumps(no))
    yes = answers.get(2, {})
    added_backend = yes.get("first", {}).get("value") or {}
    app_id = backend.app_host.removesuffix(".alt")
    step("yes: the backend, named, on kith.backends, backendschange fired",
         added_backend.get("id") == app_id and added_backend.get("url") == f"https://{app_id}.{host}"
         and added_backend.get("name") == "Extra" and added_backend.get("listed") is True
         and yes.get("backendschange", 0) >= 1 and yes.get("backends") == [app_id],
         json.dumps(yes))
