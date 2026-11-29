"""The app checks on macOS: a Debug Kith.app (macos/build.sh), whose agent
hosts the tunnel, against the test app behind two paired `kith serve`.

Debug builds are an app of their own (`com.bukholm.kith.debug`, their own
agent, data and "Kith Debug Apps" folder), so these runs never touch an
installed Kith; each run starts from none of that.

Apps are added by `kith://` links handed to Kith.app, as a browser would
(KITH_TEST_AUTO_ADD has it confirm each as the user would, and open none);
backends by the debug build's `kith://debug-backend` link. Each app opens
in its generated bundle, given the page's URL; the page posts its checks
to the test app."""

import hashlib
import json
import os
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
    """Quits what runs from `pattern` (so WebKit keeps what pages stored),
    and kills what's left after 10 s: a window still up would get the
    next run's URLs."""
    sh("/usr/bin/pkill", "-f", pattern, check=False)
    deadline = time.time() + 10
    while sh("/usr/bin/pgrep", "-f", pattern, check=False).returncode == 0:
        if time.time() > deadline:
            sh("/usr/bin/pkill", "-9", "-f", pattern, check=False)
            break
        time.sleep(0.2)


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
    sh("/usr/bin/open", "--env", "KITH_TEST_AUTO_ADD=1", str(KITH))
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
            # The newest: the longest log (reports sent at once can
            # arrive out of order).
            got = [r["log"] for r in testapp(backend, "/reports/kith") if r.get("host") == host]
            if got and done(log := max(got, key=len)):
                return log
            time.sleep(1)
        return None

    testapp(backend, "/reports/kith", method="DELETE")
    open_in(added[host], f"https://{host}/poll")
    loaded = report(lambda log: log, 60)
    first = loaded[0] if loaded else {}
    step("window.kith at load: connected, with a path",
         first.get("kith") and first.get("state") == "connected" and first.get("path") in ("direct", "relay")
         and isinstance(first.get("generation"), int) and first["generation"] >= 1, str(first))
    # docs/web-apps.md, "Phone or desktop".
    step("media queries: a mouse, (pointer: fine) and (hover: hover)",
         first.get("pointer") == "fine" and first.get("hover") is True, str(first))
    if not loaded:
        return
    backend.kill_kith_server("app")
    killed = time.time()
    # The page can't report while its server is down: the tunnel's log
    # says when it gave up on it (its "connection state" lines).
    down = tunnel_logged("state=unreachable", killed, 40)
    step("killed: unreachable within 20 s (the tunnel's log)", down is not None and down <= 20,
         f"after {down:.1f} s" if down is not None else "not in 40 s")
    backend.run_kith_server("app")
    log = report(lambda log: any(e["event"] == "online" for e in log), 90) or loaded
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



def test_offline_screen(backend, added, step):
    """The offline screen (Offline.swift, tunnel-ffi's Recovery): a page of
    the app loaded while its server is down shows it, and the page loads
    by itself once the server is back (the windows' log says so)."""
    host = backend.app_host
    if host not in added:
        pytest.skip("no bundle")
    backend.kill_kith_server("app")
    killed = time.time()
    try:
        down = tunnel_logged("state=unreachable", killed, 40)
        step("killed: unreachable (the tunnel's log)", down is not None, f"after {down:.1f} s" if down else "")
        asked = time.time()
        open_in(added[host], f"https://{host}/?offline")
        shown = tunnel_logged(f"OFFLINE_SHOWN {host}", asked, 20)
        step("a load while it's down: the offline screen", shown is not None and shown <= 5,
             f"after {shown:.1f} s" if shown is not None else "not in 20 s")
    finally:
        backend.run_kith_server("app")
    back = time.time()
    recovered = tunnel_logged(f"OFFLINE_RECOVERED {host}", back, 45)
    step("server back: the page loads by itself", recovered is not None,
         f"after {recovered:.1f} s" if recovered is not None else "not in 45 s")


def tunnel_logged(text, since, timeout):
    """Seconds from `since` (a time.time()) to the agent's first tunnel log
    line containing `text`, waiting up to `timeout`; None if none came."""
    start = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(since))
    predicate = (f'subsystem == "com.bukholm.kith" AND category == "tunnel" '
                 f'AND eventMessage CONTAINS "{text}"')
    deadline = since + timeout
    while time.time() < deadline:
        out = sh("/usr/bin/log", "show", "--start", start, "--style", "compact", "--predicate", predicate,
                 check=False).stdout
        for line in out.splitlines():
            if text in line and line[:4].isdigit():
                stamp = time.mktime(time.strptime(line[:19], "%Y-%m-%d %H:%M:%S")) + float("0" + line[19:23])
                return max(0.0, stamp - since)
        time.sleep(2)
    return None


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


def test_dialogs(backend, added, step, out):
    """The page's dialogs (the test app's /dialogs, without the pickers,
    which WebKit draws itself), answered through the window's test
    control: alert, confirm, prompt; the open panel, cancelled, then a
    file given to the input without it; a popup with no click before it,
    allowed (in another window, where the rest goes on); leaving a page that asks (stay, then leave). A reload of a
    page a form gave is a GET in WebKit, with nothing to ask."""
    host = backend.app_host
    if host not in added:
        pytest.skip("no bundle")
    testapp(backend, "/reports/dialogs", method="DELETE")
    open_in(added[host], f"https://{host}/dialogs?pickers=0")

    def at(name, timeout=30):
        wait_control(host, f"page at {name}", lambda a: a.get("value") == f"dialogs:{name}", "js",
                     script="return document.title", timeout=timeout)

    def tap(element):
        # Later, so the click's alert doesn't hold up the answer; WebKit
        # passes the click's user action on to a timer that soon.
        control(host, "js", script=f"setTimeout(() => document.getElementById('{element}').click())")

    def reported(name, timeout=30):
        return wait_for(f"report {name}", lambda: next(
            (r for r in testapp(backend, "/reports/dialogs") if r["step"] == name), None), timeout)

    def sheet(control_id):
        wait_control(host, f"sheet with {control_id}", lambda a: a.get("found"), "find", id=control_id, timeout=20)

    def answer(button):
        sheet(button)
        clicked = control(host, "click", id=button)
        if not clicked.get("ok"):
            raise TimeoutError(f"{button}: {clicked}")

    upload = CONTROL / "upload.txt"
    upload.write_bytes(os.urandom(3000).hex().encode())
    failed = None
    panel = {}
    try:
        at("start", 60)
        control(host, "front")
        tap("start")
        answer("prompt_ok")
        reported("alert")
        answer("prompt_ok")
        reported("confirm")
        sheet("prompt_field")
        control(host, "set", id="prompt_field", value="Kith tester")
        answer("prompt_ok")
        reported("prompt")

        at("file-cancel")
        tap("file-input-cancel")
        panel = wait_control(host, "the open panel", lambda a: a.get("open"), "panel", timeout=20)
        control(host, "cancel-panel")
        reported("file-cancel")
        at("file")
        control(host, "pick", paths=[str(upload)])
        tap("file-input")
        reported("file")

        reported("popup", 40)
        at("unload")
        tap("unload")
        answer("prompt_stay")
        reported("unload-stay")
        at("unload-again")
        tap("unload-again")
        answer("prompt_leave")
        reported("unload-leave")
        reported("done")
    except TimeoutError as e:
        failed = f"timed out waiting for {e}"
    got = {r["step"]: r["value"] for r in testapp(backend, "/reports/dialogs")}
    step("dialogs: all answered", failed is None, failed or "")
    for key, want in {"alert": "returned", "confirm": True, "prompt": "Kith tester"}.items():
        step(f"dialog: {key}", got.get(key) == want, f"got {got.get(key)!r}, expected {want!r}")
    step("dialog: open panel up, cancel reported", panel.get("open") and got.get("file-cancel") == "cancelled",
         json.dumps(panel))
    sent = got.get("file") or {}
    digest = hashlib.sha256(upload.read_bytes()).hexdigest()
    step("dialog: file upload, hash verified",
         sent.get("name") == "upload.txt" and sent.get("sha256") == digest
         and (sent.get("upload", {}).get("files") or [{}])[0].get("sha256") == digest, json.dumps(sent))
    step("dialog: popup allowed, opened in another window", got.get("popup") == "loaded")
    step("dialog: before-unload (stay, then leave)",
         got.get("unload-stay") == "stayed" and got.get("unload-leave") == "left")
    sent_again = [line.split(" /")[0].split()[-1] for line in (out / "testapp.log").read_text().splitlines()
                  if "/dialogs?phase=repost" in line]
    step("dialog: a form's page reloaded by GET, not sent again",
         got.get("repost") == "resent" and sent_again == ["POST", "GET"], f"{got.get('repost')!r}, {sent_again}")


def test_downloads(backend, added, step):
    """Downloads into the test control's downloads/: an attachment, `<a
    download>`, a type WebKit can't show, a blob, and the same name again
    (numbered). Each is quarantined."""
    host = backend.app_host
    if host not in added:
        pytest.skip("no bundle")
    downloads = CONTROL / "downloads"
    shutil.rmtree(downloads, ignore_errors=True)
    open_in(added[host], f"https://{host}/poll")
    pattern = bytes(i % 251 for i in range(100_000))
    cases = [
        ("attachment", "attached.bin", "'/download?name=attached.bin'", None, pattern),
        ("<a download>", "chosen.txt", "'/download?type=text/plain&size=3000'", "chosen.txt", pattern[:3000]),
        ("can't show", None, "'/download?type=application/x-kith-test&size=2000'", None, pattern[:2000]),
        ("blob", "blob.txt", "URL.createObjectURL(new Blob(['hello blob']))", "blob.txt", b"hello blob"),
        ("same name again", "attached 2.bin", "'/download?name=attached.bin'", None, pattern),
    ]
    try:
        wait_control(host, "the page", lambda a: a.get("value") == "/poll", "js",
                     script="return document.readyState === 'complete' ? location.pathname : null", timeout=60)
    except TimeoutError as e:
        step("downloads: the page", False, str(e))
        return
    for what, name, href, attr, body in cases:
        before = set(downloads.glob("*")) if downloads.exists() else set()
        control(host, "js", script=(
            f"const a = document.createElement('a'); a.href = {href};"
            + (f" a.download = {json.dumps(attr)};" if attr else "")
            + " document.body.append(a); a.click(); a.remove();"))

        def arrived():
            new = [p for p in downloads.glob("*") if p not in before] if downloads.exists() else []
            return next((p for p in new if p.stat().st_size == len(body)), None)

        try:
            path = wait_for(what, arrived, 30)
        except TimeoutError:
            step(f"download: {what}", False, f"nothing in {downloads}: {sorted(p.name for p in downloads.glob('*'))}")
            continue
        time.sleep(0.5)  # the quarantine comes once WebKit is done
        quarantine = sh("/usr/bin/xattr", "-p", "com.apple.quarantine", str(path), check=False)
        step(f"download: {what}", (name is None or path.name == name) and path.read_bytes() == body
             and quarantine.returncode == 0, f"{path.name}, quarantine: {quarantine.stdout.strip()!r}")


def test_windows(backend, added, step):
    """The app's own windows (AppProcess.swift): window.open to its pages
    opens another window, the size asked for; window.close() closes the
    page's window, the first one too; a window closing ends its page, so
    `pagehide` can close what it opened; the app quits with its last
    window. Last: it quits the app."""
    host = backend.app_host
    if host not in added:
        pytest.skip("no bundle")
    bundle = added[host]
    # A fresh process: earlier tests leave windows (the dialogs' popup).
    kill(f"{bundle}/")
    open_in(bundle, f"https://{host}/?windows")
    wait_control(host, "the page", lambda a: a.get("value") == "?windows", "js",
                 script="return location.search", timeout=60)
    before = control(host, "windows")["count"]

    opened = control(host, "js", script=(
        "window.__second = window.open('/?second', '', 'width=600,height=400'); return !!window.__second"))
    windows = wait_control(host, "a second window", lambda a: a.get("count") == before + 1, "windows")
    second = before
    page = wait_control(host, "the second page", lambda a: a.get("value", {}).get("search") == "?second", "js",
                        window=second, script="return {search: location.search, width: innerWidth}")
    step("window.open to the app: another window, the size asked for",
         opened.get("value") is True and page["value"]["width"] == 600, f"{windows['urls']}, {page['value']}")

    control(host, "js", window=second, script="window.close()")
    closed = wait_control(host, "the second window closed", lambda a: a.get("count") == before, "windows")
    step("window.close() in it: closed", closed["count"] == before, str(closed["urls"]))

    control(host, "js", window=0, script=(
        "const a = document.createElement('a'); a.href = '/?blank'; a.target = '_blank';"
        " document.body.append(a); a.click(); a.remove()"))
    linked = wait_control(host, "a target=_blank window", lambda a: a.get("count") == before + 1, "windows")
    control(host, "close", window=before)
    shut = wait_control(host, "it closed by the user", lambda a: a.get("count") == before, "windows")
    step("target=_blank link: another window; the user closes it",
         linked["urls"][-1].endswith("/?blank") and shut["count"] == before, str(linked["urls"]))

    # The first window: a main window that takes the one it opened with it.
    control(host, "js", window=0, script=(
        "const child = window.open('/?child'); addEventListener('pagehide', () => child.close())"))
    wait_control(host, "the child window", lambda a: a.get("count") == before + 1, "windows")
    control(host, "js", window=0, script="setTimeout(() => window.close())")
    try:
        wait_for("the app to quit",
                 lambda: sh("/usr/bin/pgrep", "-f", f"{bundle}/", check=False).returncode != 0, timeout=20)
        quit = True
    except TimeoutError:
        quit = False
    step("window.close() in the first window: its pagehide closes the child, and the app quits", quit,
         "" if quit else str(control(host, "windows", timeout=1)))
