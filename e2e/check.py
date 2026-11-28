"""End-to-end check runner.

Both modes start the test app on this machine with two server endpoints in
front of it (one per origin) that the SOCKS proxy reaches over iroh, so the
hosts are <endpoint id>.alt. By default they are `kith serve` in Kith's
paired mode: each makes an invite and the proxy pairs through its
kith://add link. With --open they are `dumbpipe listen-tcp`, added by their
bare tickets. A Gecko browser that routes *.alt through the proxy loads the
check page, and the runner collects the page's results. Check 9 (non-.alt
traffic bypasses the proxy) is done here by navigation.

  desktop  Firefox via geckodriver, with `kith socks` here as the proxy. The
           extension is loaded as a temporary add-on with the proxy config
           baked into config.js, and the runner sets the prefs the app sets.
  device   The installed Android app (GeckoView) on a USB-connected phone.
           The app runs the proxy and iroh itself and gets the links as the
           `add` intent extra; it passes the proxy config to the built-in
           extension over native messaging, and the extension sets prefs
           through its experiment API. Hosts come from the servers (dumbpipe
           tickets decoded here, `kith serve`'s JSON line) and are checked
           against what the app reports; tunnel counts and connect times
           come from logcat. Only the test app's port is reversed, for
           check 9.

Run through the flake so every tool is pinned:

    nix run .#desktop-check -- [--open] [--headed] [--pref name=value ...]
    nix run .#device-check  -- [--open] [--serial SERIAL]
    nix run .#device-check  -- --ui
    nix run .#device-check  -- --network

With --ui, the runner drives the app's own UI instead of the page-check
browser: About Kith and its licence notices, two `kith serve` servers, apps
added through the paste field and a kith://add VIEW intent, the page checks
in the app window, a restart that must reopen the saved app without a new
invite, every web dialog answered through the native dialogs (/dialogs on
the test app; a file upload through the debug build's file prompt hook), the
window keeping its page when its content process is killed (open and in the
background) and when the process is killed in the background, site data
persisting and cleared by removal (/storage), the offline screen with the
server stopped and its auto-retry once it is back, the not-paired screen
after `kith serve remove` and pairing again from it, a signed app from a
.kith file, a signed app updating from a release source, and removal.
Screenshots go to the out dir.

The UI check also covers web app manifests (the test app serves one per
origin, `POST /manifest`: app keeps the base minimal-ui one, other is
standalone with its own name and theme colour): names and icons on the
list and in the store; the bar's title, back, forward and reload (/nav);
no bar in standalone; the "Show navigation bar" override from the list's
menu and back from the bar's; theme colours sampled from screenshots;
task labels in Recents; a pinned shortcut accepted in the launcher's
dialog and tapped on the home screen (warm, and cold after a force-stop:
the app's own task, cached chrome); dynamic shortcuts; a manifest name
change reaching the list and the shortcut; and after removal a disabled
shortcut, deleted icons and the removed screen (opened through the debug
build's exported DebugAppWindow alias).

With --network, the runner checks the app windows' connection status
(pill, sheet, bar dot, offline screen, list) while it breaks things: a
`kith serve` killed and restarted, airplane mode, Wi-Fi off with mobile
data on, Kith force-stopped (the first connection must be direct, from
remembered addresses), a server killed and restarted under a page that
records what `window.kith` tells it, and the phone removed from a server. Both apps poll
the test app (`/poll`), whose arrival times show stalls. It is a mode of
its own rather than steps under --ui: it changes the device's network
(restored at the end, also on failure) and spends most of its time waiting
on timeouts, and --ui is long already.

What each mode covers, and how to run the emulator: docs/testing.md.
"""

import argparse
import base64
import functools
import hashlib
import http.server
import io
import json
import os
import random
import re
import shlex
import shutil
import socket
import struct
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
import zipfile
from collections import Counter
from pathlib import Path

PACKAGE = "com.bukholm.kith"
# Debug builds only: the page checks' browser, configured by intent extras.
ACTIVITY = f"{PACKAGE}/.TestBrowserActivity"
# The launcher: the app list.
HOME_ACTIVITY = f"{PACKAGE}/.HomeActivity"
# Debug builds only: an exported alias of the (unexported) app window, so
# adb can open a window for any host, e.g. the removed screen.
DEBUG_APP_WINDOW = f"{PACKAGE}/.DebugAppWindow"
LOG_TAG = "Kith"
# How long a connection problem lasts before an app window shows its pill
# (PROBLEM_DELAY_MS in ConnectionStatus.kt), in seconds.
PROBLEM_DELAY = 1.5
# tunnel-ffi's tracing output (the in-app proxy).
TUNNEL_LOG_TAG = "KithTunnel"


# --- shared -----------------------------------------------------------------


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def plain_text(path):
    """A log file's text without ANSI colour codes."""
    return re.sub(r"\x1b\[[0-9;]*m", "", path.read_text())


def host_from_ticket(ticket):
    """`tunnel_core::host_for` for an iroh endpoint ticket: "endpoint" plus
    lowercase base32 of postcard data that starts with a variant byte and
    the 32-byte endpoint id. The host is that id in z-base-32, plus .alt."""
    data = ticket.removeprefix("endpoint").upper()
    raw = base64.b32decode(data + "=" * (-len(data) % 8))
    if raw[0] != 0:
        raise ValueError(f"unknown ticket format {raw[0]}")
    z32 = str.maketrans("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", "ybndrfg8ejkmcpqxot1uwisza345h769")
    return base64.b32encode(raw[1:33]).decode().rstrip("=").translate(z32) + ".alt"


def ticket_addresses(ticket):
    """How many addresses (relay URLs, direct addresses) an endpoint
    ticket carries: the postcard length of its address set, right after
    the variant byte and the id (a one-byte varint below 128)."""
    data = ticket.removeprefix("endpoint").upper()
    raw = base64.b32decode(data + "=" * (-len(data) % 8))
    return raw[33]


def tunnels_opened(log_text):
    return log_text.count("tunnel open")


def connect_times(log_text):
    """Milliseconds to open each tunnel over iroh, in log order: for
    dumbpipe a new connection, for paired mode a stream (plus the
    connection, if none was open yet)."""
    return [int(ms) for ms in re.findall(r"connect_ms=(\d+)", log_text)]


def tunnel_stats(log_text):
    """Connect times plus the path each tunnel used (direct, relay)."""
    return {"times": connect_times(log_text),
            "paths": re.findall(r"connect_ms=\d+ path=(\w+)", log_text)}


def wait_for_port(port, timeout=10):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.5).close()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"nothing listening on {port}")


class Backend:
    """The test app, two server endpoints in front of it and, with
    `socks`, the SOCKS proxy here.

    transport: "paired" (`kith serve`) or "dumbpipe".
    socks: run `kith socks` with the links (desktop); without it, `links`
    are for the app to add.
    signed_app: a directory to sign with `kith sign` and serve over http on
    loopback, as a signed app with the other server as its backend (check
    14); `page_links` and `page_hosts` then include it.
    """

    def __init__(self, out, transport="paired", socks=False, signed_app=None):
        self.out = out
        self.transport = transport
        self.socks = socks
        self.signed_app = signed_app
        self.signed_server = None
        self.procs = []
        # `kith serve` processes by name, so the UI check can stop and
        # restart them.
        self.servers = {}
        self.proxy = None
        self.socks_log = None

    def __enter__(self):
        try:
            return self.start()
        except BaseException:
            self.__exit__()
            raise

    def start(self):
        self.app_port = free_port()
        self.app_log = self.out / "testapp.log"
        self.procs.append(subprocess.Popen(
            ["testapp", "--listen", f"127.0.0.1:{self.app_port}"],
            stderr=open(self.app_log, "w")))
        wait_for_port(self.app_port)

        if self.transport == "dumbpipe":
            tickets = [self.start_dumbpipe(name) for name in ("app", "other")]
            links = [(t, host_from_ticket(t)) for t in tickets]
        else:
            links = [self.start_kith_server(name) for name in ("app", "other")]
        self.link_list = [link for link, _ in links]
        self.links = " ".join(self.link_list)
        hosts = [host for _, host in links]

        via = {"dumbpipe": "dumbpipe", "paired": "Kith paired mode"}[self.transport]
        # Check 13: the other server as a backend of the app, with its own
        # pairing (a separate identity of the phone).
        self.backend_link = self.invite("other") if self.transport == "paired" else self.link_list[1]
        self.backend_host = f"{hosts[1].removesuffix('.alt')}.{hosts[0]}"
        # Check 14: a signed app, with the other server as its backend
        # (paired once more: another identity of the phone).
        signed_links, backends = [], [(hosts[0], self.backend_link)]
        if self.signed_app:
            self.start_signed_app()
            self.signed_backend_link = (self.invite("other") if self.transport == "paired"
                                        else self.link_list[1])
            self.signed_backend_host = f"{hosts[1].removesuffix('.alt')}.{self.signed_host}"
            signed_links = [self.signed_link]
            backends.append((self.signed_host, self.signed_backend_link))
        signed_hosts = [self.signed_host] if self.signed_app else []
        expected = hosts + signed_hosts + [self.backend_host] + (
            [self.signed_backend_host] if self.signed_app else [])
        if self.socks:
            # A fresh phone identity, so pairing really happens every run.
            identity = self.out / "identity"
            identity.unlink(missing_ok=True)
            self.socks_log = self.out / "socks.log"
            socks = subprocess.Popen(
                ["kith", "socks", "--identity", str(identity),
                 *[a for link in self.link_list + signed_links for a in ("--add", link)],
                 *[a for app, link in backends for a in ("--backend", app, link)]],
                env={**os.environ, "RUST_LOG": "info,tunnel_core=debug"},
                stdout=subprocess.PIPE, stderr=open(self.socks_log, "w"), text=True)
            self.procs.append(socks)
            line = socks.stdout.readline()
            if not line:
                raise RuntimeError(f"kith socks didn't start (see {self.socks_log})")
            self.proxy = json.loads(line)
            if self.proxy["hosts"] != expected:
                raise RuntimeError(f"kith socks serves {self.proxy['hosts']}, expected {expected}")
            print(f"test app on 127.0.0.1:{self.app_port}, SOCKS5 on 127.0.0.1:{self.proxy['port']}, via {via}")
        else:
            # The phone pairs itself, from the identity it keeps.
            print(f"test app on 127.0.0.1:{self.app_port}, no proxy here (in-app), via {via}")
        self.app_host, self.other_host = hosts
        self.host_list = hosts
        # What the page checks add: the servers' links, and the signed app's.
        self.page_links = " ".join(self.link_list + signed_links)
        self.page_hosts = hosts + signed_hosts
        # Every host the browser may reach: the allowlist, and check 10c's
        # targets.
        self.all_hosts = expected
        self.hosts = ",".join(self.all_hosts)
        self.page_url = f"http://{self.app_host}/?other={self.other_host}&backend={self.backend_host}"
        if self.signed_app:
            self.signed_page_url = (f"http://{self.signed_host}/?backend={self.signed_backend_host}"
                                    f"&other={self.app_host}")
        # For the debug test browser's `backend` extra.
        self.backend_extra = " ".join(a for pair in backends for a in pair)
        # Check 10c: a page outside .alt (the test app's loopback address)
        # sending requests to both apps.
        self.xapp_page_url = f"http://127.0.0.1:{self.app_port}/xapp-page?targets={self.hosts}"
        print(f"app host: {self.app_host}")
        return self

    def start_dumbpipe(self, name, timeout=30):
        """Starts `dumbpipe listen-tcp` in front of the test app and returns
        its ticket, which it prints on stderr once it has a home relay."""
        log = self.out / f"dumbpipe-{name}.log"
        self.procs.append(subprocess.Popen(
            ["dumbpipe", "listen-tcp", "--host", f"127.0.0.1:{self.app_port}"],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=open(log, "w")))
        deadline = time.time() + timeout
        while time.time() < deadline:
            if m := re.search(r"dumbpipe connect-tcp (\S+)", log.read_text()):
                return m.group(1)
            time.sleep(0.2)
        raise RuntimeError(f"dumbpipe printed no ticket (see {log})")

    def __exit__(self, *exc):
        for p in self.procs:
            p.terminate()
        if self.signed_server:
            self.signed_server.shutdown()

    def start_signed_app(self):
        """Copies the signed test app, signs it with a fresh publisher key
        (a new origin every run) and serves it over http on loopback."""
        src = self.out / "signed-app"
        shutil.rmtree(src, ignore_errors=True)
        shutil.copytree(self.signed_app, src)
        # From the Nix store: read-only, and kith sign writes kith.manifest.
        for path in [src, *src.rglob("*")]:
            path.chmod(0o755 if path.is_dir() else 0o644)
        key = self.out / "signed.key"
        key.unlink(missing_ok=True)
        self.signed_port = free_port()
        signed = json.loads(subprocess.run(
            ["kith", "sign", str(src), "--key", str(key), "--new-key", "--fallback", "/index.html",
             "--src", f"http://127.0.0.1:{self.signed_port}/"],
            check=True, capture_output=True, text=True).stdout)
        self.signed_link, self.signed_host = signed["link"], signed["host"]

        class Quiet(http.server.SimpleHTTPRequestHandler):
            def log_message(self, *args):
                pass

        self.signed_server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", self.signed_port), functools.partial(Quiet, directory=str(src)))
        threading.Thread(target=self.signed_server.serve_forever, daemon=True).start()
        print(f"signed app: {signed['files']} files, version {signed['version']},"
              f" served on 127.0.0.1:{self.signed_port}")

    def start_kith_server(self, name, timeout=30):
        """Starts `kith serve` in front of the test app with a fresh state
        directory, and returns a kith://add link with a one-time invite and
        the server's host."""
        state = self.out / f"serve-{name}"
        shutil.rmtree(state, ignore_errors=True)
        host = self.run_kith_server(name)
        # The server writes its address once it is bound; `kith serve
        # invite` then waits for its relay, since the link (short, the
        # default) has only the id and relay URL.
        deadline = time.time() + timeout
        while not (state / "addr").exists():
            if time.time() > deadline:
                raise RuntimeError(f"kith serve wrote no address (see {self.out / f'serve-{name}.log'})")
            time.sleep(0.2)
        link = self.invite(name)
        ticket = re.search(r"ticket=(\w+)", link).group(1)
        print(f"{name}: invite link {len(link)} chars, {ticket_addresses(ticket)} address(es) in the ticket")
        return link, host

    def run_kith_server(self, name):
        """Starts `kith serve` on the state directory of `name` (as it
        is: a restart keeps its key and allowed phones) and returns its
        host. The log is appended to."""
        state = self.out / f"serve-{name}"
        log = self.out / f"serve-{name}.log"
        server = subprocess.Popen(
            ["kith", "serve", "--upstream", f"127.0.0.1:{self.app_port}", "--state", str(state)],
            env={**os.environ, "RUST_LOG": "info,kith_server=debug"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=open(log, "a"), text=True)
        self.procs.append(server)
        self.servers[name] = server
        return json.loads(server.stdout.readline())["host"]

    def stop_kith_server(self, name):
        """Stops `kith serve` for `name` (SIGTERM: it closes its
        connections and exits)."""
        server = self.servers.pop(name)
        server.terminate()
        server.wait(timeout=15)

    def kill_kith_server(self, name):
        """Kills `kith serve` for `name` (SIGKILL, like a crash: its
        connections just go silent)."""
        server = self.servers.pop(name)
        server.kill()
        server.wait(timeout=15)

    def invite(self, name):
        """A new one-time kith://add link for server `name`."""
        invite = subprocess.run(
            ["kith", "serve", "invite", "--state", str(self.out / f"serve-{name}"), "--label", "check.py"],
            check=True, capture_output=True, text=True)
        return invite.stdout.strip()

    def socks_text(self):
        """The host-side proxy's log."""
        return plain_text(self.socks_log)

    def app_saw(self, pattern):
        return re.search(pattern, plain_text(self.app_log)) is not None

    def latest_results(self):
        url = f"http://127.0.0.1:{self.app_port}/results/latest"
        try:
            with urllib.request.urlopen(url, timeout=2) as r:
                return json.load(r)
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise


def check(name, ok, detail=""):
    return {"name": name, "ok": bool(ok), "detail": detail}


def report(checks, prompts, out, extra, stats):
    """stats: see tunnel_stats."""
    width = max(len(c["name"]) for c in checks)
    for c in checks:
        print(f"  {'PASS' if c['ok'] else 'FAIL'}  {c['name']:<{width}}  {c['detail']}")
    for text in prompts:
        print(f"  PROMPT (dismissed): {text}")
    if times := stats["times"]:
        paths = {p: stats["paths"].count(p) for p in sorted(set(stats["paths"]))}
        extra = {**extra, "iroh_connect_ms": times, "iroh_paths": paths}
        ordered = sorted(times)
        print(f"\n{len(times)} tunnels over iroh; the first took {times[0]} ms;"
              f" median {ordered[len(times) // 2]} ms, max {ordered[-1]} ms; paths: {paths}")
    passed = sum(c["ok"] for c in checks)
    print(f"\n{passed}/{len(checks)} passed. Logs in {out}")
    (out / "results.json").write_text(
        json.dumps({**extra, "checks": checks, "prompts": prompts}, indent=2))
    return 0 if passed == len(checks) else 1


def parse_pref(s):
    name, _, raw = s.partition("=")
    try:
        value = json.loads(raw)
    except json.JSONDecodeError:
        value = raw
    return name, value


# --- desktop ----------------------------------------------------------------


def build_xpi(extension_dir, config, out_dir):
    """Packs the extension with the proxy config baked into config.js.

    experiment_apis is dropped: release Firefox only allows experiments in
    privileged add-ons, and on desktop the runner sets prefs itself.
    """
    xpi = out_dir / "kith.xpi"
    with zipfile.ZipFile(xpi, "w") as z:
        for path in sorted(extension_dir.rglob("*")):
            name = str(path.relative_to(extension_dir))
            if name == "config.js":
                z.writestr(name, f"globalThis.TUNNEL_CONFIG = {json.dumps(config)};\n")
            elif name == "manifest.json":
                manifest = json.loads(path.read_text())
                manifest.pop("experiment_apis", None)
                z.writestr(name, json.dumps(manifest, indent=2))
            elif path.is_file():
                # writestr, not write: Nix store mtimes (1970) predate ZIP's epoch.
                z.writestr(name, path.read_bytes())
    return xpi


def run_desktop(args, out):
    from selenium import webdriver
    from selenium.common.exceptions import UnexpectedAlertPresentException
    from selenium.webdriver.firefox.options import Options
    from selenium.webdriver.firefox.service import Service

    def wait_for_results(driver, prompts):
        """Polls for the page's report. Browser prompts (e.g. the insecure
        form submission warning) are dismissed by WebDriver; their text is
        recorded because the page can't see them."""
        deadline = time.time() + args.timeout
        while time.time() < deadline:
            try:
                results = driver.execute_script("return window.__results ?? null")
            except UnexpectedAlertPresentException as e:
                prompts.append(" ".join((e.alert_text or "").split()))
                continue
            if results:
                return results
            time.sleep(0.5)
        raise RuntimeError("page never reported results (see checks.png)")

    with Backend(out, transport=args.transport, socks=True, signed_app=args.signed_app) as backend:
        xpi = build_xpi(args.extension, backend.proxy, out)

        opts = Options()
        opts.binary_location = args.firefox
        if not (args.headed or args.keep_open):
            opts.add_argument("-headless")
        prefs = {
            # Harness-only: show raw JSON so check 9 can read /whoami.
            "devtools.jsonview.enabled": False,
            # What the app sets (Engine.prefs in the Android app).
            "dom.securecontext.allowlist": backend.hosts,
            "browser.fixup.fallback-to-https": False,
            "security.warn_submit_secure_to_insecure": False,
            "network.http.max-persistent-connections-per-server": 32,
        }
        prefs.update(dict(args.pref))
        for name, value in prefs.items():
            opts.set_preference(name, value)

        driver = webdriver.Firefox(
            service=Service(executable_path=shutil.which("geckodriver"),
                            log_output=str(out / "geckodriver.log")),
            options=opts)
        try:
            caps = driver.capabilities
            print(f"{caps.get('browserName')} {caps.get('browserVersion')}; prefs: {prefs}")
            driver.install_addon(str(xpi), temporary=True)
            driver.set_page_load_timeout(60)

            driver.get(backend.page_url)
            prompts = []
            try:
                page = wait_for_results(driver, prompts)
            finally:
                driver.save_screenshot(str(out / "checks.png"))
            print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
            checks = list(page["checks"])

            # 10c. A page outside .alt can't reach the apps.
            driver.get(backend.xapp_page_url)
            checks += wait_for_results(driver, prompts)["checks"]

            # 14. A signed app, served by `kith socks` from verified files.
            driver.get(backend.signed_page_url)
            try:
                checks += wait_for_results(driver, prompts)["checks"]
            finally:
                driver.save_screenshot(str(out / "signed.png"))

            # 9. Hosts outside *.alt go direct.
            driver.get(f"http://127.0.0.1:{backend.app_port}/whoami")
            body = driver.execute_script("return document.body.innerText")
            try:
                host = json.loads(body)["host"]
                checks.append(check("9 direct (loopback)",
                                    host == f"127.0.0.1:{backend.app_port}", f"Host: {host}"))
            except (ValueError, KeyError):
                checks.append(check("9 direct (loopback)", False, body[:200]))
            if not args.no_internet:
                driver.get("https://example.com/")
                checks.append(check("9 direct (internet)", "Example" in driver.title,
                                    f"title: {driver.title!r}"))

            code = report(checks, prompts, out,
                          {"mode": "desktop", "transport": args.transport, "prefs": prefs},
                          tunnel_stats(backend.socks_text()))
            if args.keep_open:
                input("Press Enter to close the browser… ")
            return code
        finally:
            driver.quit()


# --- device -----------------------------------------------------------------


class Device:
    def __init__(self, serial, out):
        self.prefix = ["adb"] + (["-s", serial] if serial else [])
        self.out = out

    def adb(self, *args, check=True):
        return subprocess.run(self.prefix + list(args), check=check,
                              capture_output=True, text=True).stdout

    def launch(self, **extras):
        """Force-stops the app (fresh GeckoRuntime), clears logcat, starts it."""
        self.adb("logcat", "-c")
        cmd = ["am", "start", "-S", "-W", "-n", ACTIVITY]
        for key, value in extras.items():
            if isinstance(value, bool):
                cmd += ["--ez", key, "true" if value else "false"]
            elif isinstance(value, int):
                cmd += ["--ei", key, str(value)]
            else:
                cmd += ["--es", key, str(value)]
        # adb joins arguments and runs them through the device shell.
        self.adb("shell", shlex.join(cmd))

    def log(self):
        return self.adb("logcat", "-d", "-v", "brief", f"{LOG_TAG}:V", f"{TUNNEL_LOG_TAG}:V",
                        "GeckoConsole:V", "*:S")

    def wait_for_log(self, pattern, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            m = re.search(pattern, self.log())
            if m:
                return m
            time.sleep(0.5)
        return None

    def save_log(self, name):
        (self.out / f"logcat-{name}.txt").write_text(self.log())


def prompts_in(log):
    return [m.group(1) for m in re.finditer(r"PROMPT (.*)", log)]


def run_device(args, out):
    dev = Device(args.serial, out)
    model = dev.adb("shell", "getprop", "ro.product.model").strip()
    if not model:
        raise RuntimeError("no device (check `adb devices`)")
    if args.install:
        print(f"installing {args.install}")
        dev.adb("install", "-r", str(args.install))
    version = dev.adb("shell", "dumpsys", "package", PACKAGE)
    if "versionName" not in version:
        raise RuntimeError(f"{PACKAGE} not installed; run `./gradlew installDebug` in android/")

    # Prefs set through the experiment API persist in the GeckoView profile.
    # Start from a clean profile so a pass proves they were applied at runtime.
    # This also deletes the in-app tunnel's master secret, so the phone pairs
    # with a fresh identity.
    dev.adb("shell", "pm", "clear", PACKAGE)

    with Backend(out, transport=args.transport, signed_app=args.signed_app) as backend:
        dev.adb("reverse", f"tcp:{backend.app_port}", f"tcp:{backend.app_port}")
        # The signed app's source, at the same address on the phone.
        dev.adb("reverse", f"tcp:{backend.signed_port}", f"tcp:{backend.signed_port}")
        checks, prompts, stats, info = [], [], {"times": []}, {}
        try:
            # Main run: the page checks.
            print(f"device: {model}; running page checks…")
            # Every launch is a new process, so the app adds the links each
            # time; after the first, pairing finds the phone already allowed.
            dev.launch(url=backend.page_url, add=backend.page_links, backend=backend.backend_extra)
            ready = wait_for_tunnel(dev, backend, checks)
            if ready:
                info["tunnel_ready"] = ready
                print(f"in-app tunnel ready: {ready}")
            msg = wait_for_config(dev, backend.all_hosts, 60)
            configured = msg is not None
            log = dev.log()
            if m := re.search(r"EXTENSION_INSTALL_FAILED.*", log):
                checks.append(check("1B extension installed", False, m.group(0)))
            if configured:
                applied = msg.get("prefs", {})
                allowlist = applied.get("dom.securecontext.allowlist") or ""
                # Order doesn't matter; the in-app tunnel sends all its hosts.
                ok = msg.get("ok") and set(allowlist.split(",")) == set(backend.all_hosts)
                checks.append(check("1B prefs via experiment API", ok,
                                    json.dumps(applied) if msg.get("ok") else msg.get("error")))
            else:
                checks.append(check("1B prefs via experiment API", False,
                                    "extension never confirmed config (see logcat-main.txt)"))

            deadline = time.time() + args.timeout
            page = None
            while configured and time.time() < deadline and not page:
                page = backend.latest_results()
                time.sleep(1)
            dev.save_log("main")
            main_log = dev.log()
            prompts += prompts_in(main_log)
            stats = tunnel_stats(main_log)
            if page:
                print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
                checks += page["checks"]
            else:
                checks.append(check("page checks", False, "page never reported results"))

            # 14. A signed app, served by the in-app tunnel from verified
            # files (installed by the first launch, loaded from storage
            # now). It reports through its backend.
            dev.launch(url=backend.signed_page_url, add=backend.page_links, backend=backend.backend_extra)
            deadline = time.time() + 90
            signed = None
            while time.time() < deadline and not signed:
                latest = backend.latest_results()
                signed = latest if latest and latest["url"] == backend.signed_page_url else None
                time.sleep(1)
            checks += signed["checks"] if signed else [check("14 signed app", False,
                                                             "page never reported results")]
            dev.save_log("signed-app")

            # 10c. A page outside .alt can't reach the apps.
            dev.launch(url=backend.xapp_page_url, add=backend.page_links, backend=backend.backend_extra)
            deadline = time.time() + 90
            xapp = None
            while time.time() < deadline and not xapp:
                latest = backend.latest_results()
                xapp = latest if latest and latest["url"] == backend.xapp_page_url else None
                time.sleep(1)
            checks += xapp["checks"] if xapp else [check("10c from a non-.alt page: blocked", False,
                                                         "page never reported results")]
            dev.save_log("xapp-page")

            # 9. Hosts outside *.alt go direct.
            whoami = f"http://127.0.0.1:{backend.app_port}/whoami"
            dev.launch(url=whoami, add=backend.links)
            stop = dev.wait_for_log(r"PAGE_STOP url=\S*/whoami success=(\w+)", 60)
            seen = backend.app_saw(rf"GET /whoami host=127\.0\.0\.1:{backend.app_port}")
            checks.append(check("9 direct (loopback)", stop and stop.group(1) == "true" and seen,
                                "testapp saw Host: 127.0.0.1" if seen else "no direct request seen"))
            dev.save_log("direct-loopback")
            # A new process: the master secret must have been read back,
            # or pairing again would have been refused.
            info["identity_persisted"] = "master secret loaded" in dev.log()

            if not args.no_internet:
                dev.launch(url="https://example.com/", add=backend.links)
                title = dev.wait_for_log(r"TITLE (Example Domain)", 60)
                checks.append(check("9 direct (internet)", title,
                                    "title: Example Domain" if title else "page didn't load"))
                dev.save_log("direct-internet")

            # Fail closed: no config ever reaches the extension, so *.alt
            # loads must error rather than go direct. The tunnel still runs,
            # so this also shows the extension, not a missing proxy, is what
            # holds the request back.
            dev.launch(url=f"http://{backend.app_host}/?failclosed", skip_config=True, add=backend.links)
            failed = dev.wait_for_log(
                rf"(LOAD_ERROR uri=http://{re.escape(backend.app_host)}/\?failclosed.*"
                r"|PAGE_STOP url=\S*failclosed success=false)",
                60)
            detail = failed.group(1) if failed else "load didn't fail"
            ok = bool(failed)
            if not dev.wait_for_log(r"TUNNEL_READY", 30):
                ok = False
                detail += "; in-app tunnel never became ready"
            leaked = tunnels_opened(dev.log()) > 0 or backend.app_saw(r"failclosed")
            if leaked:
                detail += "; but a request got through"
            checks.append(check("1B fail closed without config", ok and not leaked, detail))
            dev.save_log("fail-closed")
        finally:
            dev.adb("reverse", "--remove-all", check=False)

        return report(checks, prompts, out,
                      {"mode": "device", "transport": args.transport, "model": model, **info},
                      stats)


def allowlist_of(msg):
    """The hosts a CONFIGURED message says are on the allowlist."""
    allowlist = (msg.get("prefs") or {}).get("dom.securecontext.allowlist") or ""
    return set(filter(None, allowlist.split(",")))


def wait_for_config(dev, hosts, timeout):
    """The extension's confirmation of a config that allows exactly
    `hosts`. The app sends a new config whenever its host list changes (the
    in-app tunnel's first one may have no hosts yet), so this waits for the
    right one; on timeout it returns the last one seen, or None."""
    deadline = time.time() + timeout
    last = None
    while True:
        for m in re.finditer(r"CONFIGURED (\{.*\})", dev.log()):
            last = json.loads(m.group(1))
            if last.get("ok") and allowlist_of(last) == set(hosts):
                return last
        if time.time() > deadline:
            return last
        time.sleep(0.5)


def wait_for_tunnel(dev, backend, checks, timeout=90):
    """Waits for the in-app tunnel to add every link. Returns the marker
    line, or None after adding a failed check (only on failure: a pass
    adds no check)."""
    m = dev.wait_for_log(r"(TUNNEL_READY port=(\d+) hosts=\[(.*)\]|TUNNEL_ADD_FAILED.*)", timeout)
    if not m or not m.group(1).startswith("TUNNEL_READY"):
        checks.append(check("3 in-app tunnel ready", False,
                            m.group(1) if m else f"no TUNNEL_READY within {timeout} s"))
        return None
    hosts = m.group(3).split(",")
    if hosts != backend.page_hosts:
        checks.append(check("3 in-app tunnel ready", False,
                            f"app reports hosts {hosts}, expected {backend.page_hosts}"))
        return None
    return m.group(1)


# --- device UI (app list) -----------------------------------------------------


class Ui:
    """Drives the app's native UI through uiautomator. The Compose screens
    expose their test tags as resource ids."""

    def __init__(self, dev):
        self.dev = dev

    def dump(self):
        """The current window hierarchy as a list of node attribute dicts,
        or None while the UI isn't idle enough to dump."""
        out = self.dev.adb("shell", "uiautomator dump /sdcard/kith-ui.xml >/dev/null 2>&1 && "
                           "cat /sdcard/kith-ui.xml", check=False)
        start = out.find("<?xml")
        if start < 0:
            return None
        try:
            root = ET.fromstring(out[start:])
        except ET.ParseError:
            return None
        return [n.attrib for n in root.iter("node")]

    def find(self, nodes, rid=None, text=None):
        for n in nodes or []:
            if rid is not None and n.get("resource-id") != rid:
                continue
            if text is not None and text not in n.get("text", ""):
                continue
            return n
        return None

    def wait(self, rid=None, text=None, timeout=30, gone=False):
        """Waits for a node (or, with gone, for it to disappear)."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            nodes = self.dump()
            if nodes is not None:
                node = self.find(nodes, rid, text)
                if bool(node) != gone:
                    return node or True
            time.sleep(0.3)
        raise RuntimeError(f"UI: {'still' if gone else 'no'} node rid={rid} text={text}"
                           f" after {timeout} s")

    def tap(self, node=None, rid=None, text=None, timeout=30, long=False, fx=0.5):
        """Taps a node, at fraction `fx` of its width (list rows: near the
        left, clear of a picture-in-picture window at the top right)."""
        node = node or self.wait(rid, text, timeout)
        # Confirm buttons are disabled for a moment after their dialog
        # appears (rememberArmed): a tap then would be lost.
        deadline = time.time() + timeout
        while node.get("enabled") == "false" and time.time() < deadline:
            time.sleep(0.3)
            node = self.find(self.dump(), node.get("resource-id") or None, text) or node
        x1, y1, x2, y2 = bounds(node)
        x, y = x1 + int((x2 - x1) * fx), (y1 + y2) // 2
        if long:
            self.dev.adb("shell", "input", "swipe", str(x), str(y), str(x), str(y), "800")
        else:
            self.dev.adb("shell", "input", "tap", str(x), str(y))

    def type(self, text):
        # `input text` takes %s for a space.
        self.dev.adb("shell", shlex.join(["input", "text", text.replace(" ", "%s")]))

    def type_slowly(self, text):
        """One key at a time: fields that check each keystroke (the time
        input) drop keys that arrive in one batch."""
        for ch in text:
            self.type(ch)
            time.sleep(0.2)

    def size(self):
        return tuple(map(int, re.search(r"(\d+)x(\d+)", self.dev.adb("shell", "wm", "size")).groups()))

    def tap_center(self):
        """The middle of the screen: the test pages put the control to tap
        there, filling the window (web content isn't in the UI dump)."""
        w, h = self.size()
        self.dev.adb("shell", "input", "tap", str(w // 2), str(h // 2))

    def wait_desc(self, desc, timeout=30):
        """A node whose content description contains `desc`."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            for n in self.dump() or []:
                if desc in n.get("content-desc", ""):
                    return n
            time.sleep(0.3)
        raise RuntimeError(f"UI: no node with description {desc!r} after {timeout} s")

    def focus(self):
        return self.dev.adb("shell", "dumpsys window | grep mCurrentFocus").strip()

    def wait_text(self, rid, text, timeout=30):
        """Waits for node `rid` to have exactly `text`. Returns the text
        it has at the end."""
        deadline = time.time() + timeout
        got = None
        while time.time() < deadline:
            node = self.find(self.dump(), rid)
            got = node.get("text") if node else None
            if got == text:
                break
            time.sleep(0.3)
        return got

    def pixels(self):
        """The screen as (width, height, RGBA bytes): `screencap` without
        -p writes a small header (width, height, format, and on newer
        Androids the colour space), then the raw pixels."""
        data = subprocess.run(self.dev.prefix + ["exec-out", "screencap"],
                              check=True, capture_output=True).stdout
        w, h, fmt = struct.unpack("<III", data[:12])
        if fmt != 1:
            raise RuntimeError(f"screencap format {fmt}, expected RGBA_8888")
        return w, h, data[len(data) - w * h * 4:]

    def row_color(self, y, shot=None):
        """The most common colour in screen row `y` (a band of colour with
        icons or text on it), as "#rrggbb"."""
        w, _, px = shot or self.pixels()
        row = px[y * w * 4:(y + 1) * w * 4]
        counts = Counter(bytes(row[x * 4:x * 4 + 3]) for x in range(0, w, 2))
        return "#" + counts.most_common(1)[0][0].hex()

    def screenshot(self, path):
        data = subprocess.run(self.dev.prefix + ["exec-out", "screencap", "-p"],
                              check=True, capture_output=True).stdout
        path.write_bytes(data)
        print(f"  screenshot {path}")


def bounds(node):
    """A UI dump node's bounds: x1, y1, x2, y2."""
    return tuple(map(int, re.findall(r"\d+", node["bounds"])))


def testapp(backend, path, data=None, method=None):
    """A request to the test app's runner endpoints: JSON `data` is
    POSTed; returns the parsed answer, if any."""
    req = urllib.request.Request(
        f"http://127.0.0.1:{backend.app_port}{path}", method=method or ("POST" if data is not None else "GET"),
        data=None if data is None else json.dumps(data).encode(),
        headers={"Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=5) as r:
        body = r.read()
    return json.loads(body) if body else None


def short_id(host):
    """iroh's short form of the endpoint id behind `host`
    (`EndpointId::fmt_short`, the `remote=` in the tunnel's logs): the
    first 5 bytes in hex."""
    z32 = host.removesuffix(".alt").upper()
    data = z32.translate(str.maketrans("YBNDRFG8EJKMCPQXOT1UWISZA345H769", "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"))
    return base64.b32decode(data + "=" * (-len(data) % 8))[:5].hex()


def without_invite(link):
    """A kith://add link minus its one-time invite."""
    return re.sub(r"&invite=[^&]*", "", link)


def short_fingerprint(host):
    return f"{host[:4]}-{host[4:8]}"


def paired_clients(state):
    """Phone ids on a `kith serve` server's allowed list."""
    out = subprocess.run(["kith", "serve", "clients", "--state", str(state)],
                         check=True, capture_output=True, text=True).stdout
    return [line.split()[0] for line in out.splitlines()[1:] if line.strip()]


def colors_close(a, b, tolerance=6):
    """Whether two "#rrggbb" colours differ by at most `tolerance` per channel."""
    return all(abs(int(a[i:i + 2], 16) - int(b[i:i + 2], 16)) <= tolerance for i in (1, 3, 5))


def shortcut(dev, host):
    """App `host`'s shortcut (id `app:<host>`) as `dumpsys shortcut` shows
    it in our package's list: {"flags": "DynPinIc…", "text": the whole
    entry}, or None. Flags: Dyn (dynamic), Pin (pinned), Dis (disabled)."""
    dump = dev.adb("shell", "dumpsys", "shortcut")
    m = re.search(rf"ShortcutInfo \{{id=app:{re.escape(host)}, flags=0x[0-9a-f]+ \[([^\]]*)\]"
                  rf"(.*?)(?=ShortcutInfo \{{|\n\s*\n)", dump, re.S)
    return {"flags": m.group(1), "text": m.group(2)} if m else None


def app_windows(dev):
    """Kith's live activities, from `dumpsys activity activities`: a dict
    per activity with its task id, component, the host in its
    kith-app:// data (or None) and its task description's label."""
    dump = dev.adb("shell", "dumpsys", "activity", "activities")
    windows = []
    for block in re.split(r"\* Hist +#\d+: ", dump)[1:]:
        head = re.match(r"ActivityRecord\{\S+ \S+ (\S+) t(\d+)", block)
        if not head or not head.group(1).startswith(PACKAGE):
            continue
        host = re.search(r"dat=kith-app://([^/\s]+)", block)
        label = re.search(r'taskDescription: label="(.*?)" icon', block)
        windows.append({"component": head.group(1), "task": int(head.group(2)),
                        "host": host and host.group(1), "label": label and label.group(1)})
    return windows


def resumed_task(dev):
    """The resumed activity's task id, or None."""
    m = re.search(r"ResumedActivity: ActivityRecord\{\S+ \S+ \S+ t(\d+)",
                  dev.adb("shell", "dumpsys", "activity", "activities"))
    return m and int(m.group(1))


def recent_tasks(dev, host):
    """Ids of the tasks in Recents whose intent opens app `host`."""
    tasks = []
    for block in dev.adb("shell", "dumpsys", "activity", "recents").split("* Recent #")[1:]:
        task = re.match(r"\d+: Task\{\S+ #(\d+)", block)
        intent = re.search(r"\n\s*intent=\{(.*)\}", block)
        if task and intent and re.search(rf"dat=kith-app://{re.escape(host)}(?![\w.])", intent.group(1)):
            tasks.append(int(task.group(1)))
    return tasks


def run_ui(args, out):
    """The app list end to end: add one app by pasting its kith://add link
    and one through a VIEW intent (as when the system camera scans its QR
    code), run the page checks in the app window, restart the app and open
    the saved app without a new invite, check the manifests' chrome and
    shortcuts, dialogs, the window keeping its page when processes are
    killed, storage, offline and not paired, a signed app from a .kith
    file, then remove both."""
    dev = Device(args.serial, out)
    ui = Ui(dev)
    model = dev.adb("shell", "getprop", "ro.product.model").strip()
    if not model:
        raise RuntimeError("no device (check `adb devices`)")
    dev.adb("shell", "pm", "clear", PACKAGE)
    dev.adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
    dev.adb("shell", "wm", "dismiss-keyguard", check=False)
    # A screen that dims and sleeps during the long waits eats taps.
    dev.adb("shell", "svc", "power", "stayon", "usb", check=False)
    checks, info = [], {}
    # The test app's base manifest (app keeps it: minimal-ui) and other's
    # members over it.
    APP_THEME = "#1b5e20"
    OTHER_NAME, OTHER_NAME_2, OTHER_SHORT_2 = "Kith Other", "Kith Other Renamed", "Other 2"
    OTHER_THEME = "#0d47a1"
    OTHER_MANIFEST = {"display": "standalone", "name": OTHER_NAME, "short_name": "Other",
                      "theme_color": OTHER_THEME}

    def step(name, ok, detail=""):
        checks.append(check(name, ok, detail))
        print(f"  {'PASS' if ok else 'FAIL'}  {name}  {detail}")
        return ok

    def store():
        text = dev.adb("shell", "run-as", PACKAGE, "cat", "files/apps.json", check=False)
        try:
            return json.loads(text)["apps"]
        except (ValueError, KeyError):
            return None

    def results_count():
        return plain_text(backend.app_log).count("check results")

    def wait_for_page(url, before, timeout):
        """The page's results for url, once it has reported after `before`."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            if results_count() > before:
                page = backend.latest_results()
                if page and page["url"] == url:
                    return page
            time.sleep(1)
        return None

    def page_checks(name, page):
        if not page:
            return step(name, False, "page never reported results")
        failed = [c["name"] for c in page["checks"] if not c["ok"]]
        return step(name, not failed, f"{len(page['checks']) - len(failed)}/{len(page['checks'])} passed"
                    + (f"; failed: {failed}" if failed else ""))

    def home(clear_log=False, stop=False):
        if clear_log:
            dev.adb("logcat", "-c")
        dev.adb("shell", shlex.join(["am", "start", "-W"] + (["-S"] if stop else [])
                                    + ["-n", HOME_ACTIVITY]))


    def landing(host, path):
        """Where the app window's / goes on the test app ("" for the
        check page)."""
        req = urllib.request.Request(
            f"http://127.0.0.1:{backend.app_port}/landing", method="POST",
            data=json.dumps({host: path}).encode(), headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=5).close()

    def reports(name):
        url = f"http://127.0.0.1:{backend.app_port}/reports/{name}"
        with urllib.request.urlopen(url, timeout=5) as r:
            return json.load(r)

    def clear_reports(name):
        req = urllib.request.Request(f"http://127.0.0.1:{backend.app_port}/reports/{name}",
                                     method="DELETE")
        urllib.request.urlopen(req, timeout=5).close()

    def wait_report(name, step_name=None, count=None, timeout=60):
        """The first report of `step_name` (or the `count`th report)."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            got = reports(name)
            if step_name is not None:
                for r in got:
                    if r.get("step") == step_name:
                        return r["value"]
            elif len(got) >= count:
                return got[count - 1]
            time.sleep(0.5)
        raise RuntimeError(f"no {name} report {step_name or count} after {timeout} s;"
                           f" got {reports(name)}")

    def wait_title(title, timeout=60):
        if not dev.wait_for_log(rf"(?m)TITLE {re.escape(title)}\s*$", timeout):
            raise RuntimeError(f"page never showed {title}")

    def open_fresh(host):
        """A new process and window for `host`, opened from the list (the
        window's task would otherwise keep its page)."""
        dev.adb("shell", "am", "force-stop", PACKAGE)
        home(clear_log=True)
        for _ in range(3):
            ui.tap(rid=f"app:{host}", fx=0.2)
            if dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 5):
                return
        raise RuntimeError(f"tapping {host} didn't open it")

    def dialog_checks(host):
        landing(host, "/dialogs")
        clear_reports("dialogs")
        open_fresh(host)
        wait_title("dialogs:start")
        ui.tap_center()

        ui.wait(rid="prompt_alert")
        ui.screenshot(out / "dialog-alert.png")
        ui.tap(rid="prompt_ok")
        ui.wait(rid="prompt_confirm")
        ui.screenshot(out / "dialog-confirm.png")
        ui.tap(rid="prompt_ok")
        ui.wait(rid="prompt_text")
        ui.tap(rid="prompt_field")
        dev.adb("shell", "input", "keyevent", "KEYCODE_MOVE_END", *(["KEYCODE_DEL"] * 10))
        ui.type("Kith tester")
        ui.wait(text="Kith tester")
        ui.screenshot(out / "dialog-prompt.png")
        ui.tap(rid="prompt_ok")

        wait_title("dialogs:select")
        ui.tap_center()
        ui.wait(rid="prompt_choice")
        ui.screenshot(out / "dialog-select.png")
        ui.tap(rid="choice:Banana")

        def pick_day(title, day, screenshot=None, next_month=False):
            wait_title(title)
            ui.tap_center()
            ui.wait(rid="prompt_date")
            if screenshot:
                ui.screenshot(out / screenshot)
            if next_month:
                ui.tap(ui.wait_desc("Change to next month"))
            ui.tap(text=day)
            ui.tap(rid="prompt_ok")

        pick_day("dialogs:date", "October 21, 2026", "dialog-date.png")
        pick_day("dialogs:month", "November 12, 2026", next_month=True)
        pick_day("dialogs:week", "October 28, 2026")

        # Material 3's TimeInput is picky about keys: keys sent in one quick
        # batch (`input keyevent A B C`) can move the focus instead of
        # editing; a digit that would make three is dropped unless the
        # cursor was at the start (then it replaces the value); an hour
        # above 1 (12-hour clock) moves on to the minutes, and on the
        # emulator's keyboard that digit lands there too; any other key
        # with the cursor at the start of the minutes jumps back to the
        # hour. So: one key at a time, hour 01, then the untouched minutes,
        # typed from the start where a fresh dialog has its cursor. A retry
        # opens a fresh dialog.
        wait_title("dialogs:time")
        for attempt in range(3):
            if attempt:
                ui.tap(rid="prompt_cancel")
                ui.wait(rid="prompt_time", gone=True)
            ui.tap_center()
            ui.wait(rid="prompt_time")
            ui.tap(ui.wait_desc("hour"))
            # Keys sent while the keyboard is still opening get lost.
            time.sleep(1.5)
            for key in ("KEYCODE_MOVE_END", "KEYCODE_DEL", "KEYCODE_DEL"):
                dev.adb("shell", "input", "keyevent", key)
                time.sleep(0.3)
            ui.type_slowly("01")
            ui.tap(ui.wait_desc("minute"), fx=0.1)
            time.sleep(0.5)
            ui.type_slowly("30")
            nodes = ui.dump()
            if ui.find(nodes, text="01") and ui.find(nodes, text="30"):
                break
        ui.screenshot(out / "dialog-time.png")
        ui.tap(rid="prompt_ok")

        pick_day("dialogs:datetime", "October 22, 2026")
        ui.wait(rid="prompt_time")
        ui.tap(rid="prompt_ok")

        wait_title("dialogs:multi")
        ui.tap_center()
        ui.wait(rid="prompt_choice")
        for label in ("Red", "Green", "Blue", "Yellow"):
            node = ui.wait(rid=f"choice:{label}")
            if (node.get("checked") == "true") != (label in ("Green", "Blue")):
                ui.tap(node)
        ui.wait(rid="choice:Blue")
        ui.screenshot(out / "dialog-multi.png")
        ui.tap(rid="prompt_ok")

        # The system picker: open it, then back out.
        wait_title("dialogs:file-cancel")
        ui.tap_center()
        deadline = time.time() + 20
        while "documentsui" not in (picker := ui.focus()) and time.time() < deadline:
            time.sleep(0.3)
        time.sleep(1)  # let it draw its contents
        ui.screenshot(out / "file-picker.png")
        dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
        wait_report("dialogs", "file-cancel", timeout=20)

        # The debug hook answers with a file pushed into the app's cache.
        upload = out / "upload.txt"
        upload.write_bytes(os.urandom(3000).hex().encode())
        dev.adb("push", str(upload), "/data/local/tmp/kith-upload.txt")
        dev.adb("shell", "run-as", PACKAGE, "cp", "/data/local/tmp/kith-upload.txt", "cache/kith-upload.txt")
        dev.adb("shell", "setprop", "debug.kith.file_prompt", "kith-upload.txt")
        try:
            wait_title("dialogs:file")
            ui.tap_center()
            sent = wait_report("dialogs", "file", timeout=30)
        finally:
            dev.adb("shell", "setprop", "debug.kith.file_prompt", "''")

        # No user action for 6 s, then window.open: the popup blocker asks.
        wait_report("dialogs", "popup", timeout=40)
        wait_title("dialogs:unload")
        ui.tap_center()
        ui.wait(rid="prompt_beforeunload")
        ui.tap(rid="prompt_stay")
        wait_title("dialogs:unload-again")
        ui.tap_center()
        ui.wait(rid="prompt_beforeunload")
        ui.tap(rid="prompt_leave")
        ui.wait(rid="prompt_repost")
        ui.screenshot(out / "dialog-repost.png")
        ui.tap(rid="prompt_resend")
        wait_report("dialogs", "done", timeout=30)
        dev.save_log("ui-dialogs")

        got = {r["step"]: r["value"] for r in reports("dialogs")}
        log = dev.log()
        info["dialog_reports"] = got
        expect = {
            "alert": "returned", "confirm": True, "prompt": "Kith tester", "select": "banana",
            "date": "2026-10-21", "month": "2026-11", "week": "2026-W44", "time": "01:30",
            "datetime": "2026-10-22T09:45", "multi": ["green", "blue"],
        }
        for key, want in expect.items():
            step(f"dialog: {key}", got.get(key) == want, f"got {got.get(key)!r}, expected {want!r}")
        step("dialog: system file picker opened, cancel reported",
             "documentsui" in picker and got.get("file-cancel") == "cancelled", picker)
        local = hashlib.sha256(upload.read_bytes()).hexdigest()
        files = (sent.get("upload") or {}).get("files") or [{}]
        step("dialog: file upload (debug hook), hash verified",
             sent.get("sha256") == local and files[0].get("sha256") == local
             and sent.get("size") == upload.stat().st_size and "debug hook" in log,
             f"page {sent.get('sha256', '')[:12]}, server {files[0].get('sha256', '')[:12]},"
             f" local {local[:12]}")
        step("dialog: popup allowed, opened in the window",
             re.search(r"PROMPT popup \S*phase=popup same_origin=true", log) and got.get("popup") == "loaded")
        step("dialog: before-unload (stay, then leave)",
             got.get("unload-stay") == "stayed" and got.get("unload-leave") == "left"
             and "PROMPT_ANSWER beforeunload stay" in log and "PROMPT_ANSWER beforeunload leave" in log)
        posts = plain_text(backend.app_log).count("POST /dialogs?phase=repost")
        step("dialog: repost confirmation", got.get("repost") == "resent" and posts == 2,
             f"{posts} POSTs")
        landing(host, "")

    def storage_checks(host, link):
        landing(host, "/storage")
        clear_reports("storage")
        open_fresh(host)
        first = wait_report("storage", count=1)
        # localStorage and cookies reach the disk a few seconds after they
        # are set; force-stopping before that loses them.
        written = ""
        deadline = time.time() + 30
        while time.time() < deadline:
            written = dev.adb("shell", f"run-as {PACKAGE} grep -rl {first.get('set')} files/mozilla",
                              check=False)
            if "cookies.sqlite" in written and "/ls/" in written:
                break
            time.sleep(1)
        info["storage_written"] = written.split()
        open_fresh(host)
        second = wait_report("storage", count=2)
        info["storage_visits"] = [first, second]
        markers = ("localStorage", "cookie", "indexedDB")
        step("storage: markers persist across visits",
             not any(first.get("found", {}).values())
             and all(second.get("found", {}).get(m) == first.get("set") for m in markers),
             json.dumps(second.get("found")))

        # Remove it, then add it again without an invite: the server still
        # allows this phone (same derived identity), so the probe says so.
        home(clear_log=True)
        ui.tap(rid=f"menu:{host}")
        ui.tap(rid="remove")
        ui.tap(rid="confirm_remove")
        if not dev.wait_for_log(rf"APP_REMOVED host={re.escape(host)}", 20):
            raise RuntimeError("removal never finished")
        ui.tap(rid="add_app")
        ui.tap(rid="paste_field")
        ui.type(without_invite(link))
        ui.tap(rid="paste_next")
        ui.wait(rid="confirm_dialog")
        deadline = time.time() + 30
        probe = ui.wait(rid="probe_result")
        while "Checking" in probe.get("text", "") and time.time() < deadline:
            time.sleep(0.5)
            probe = ui.wait(rid="probe_result")
        ui.screenshot(out / "confirm-probe.png")
        step("add without invite: confirmation shows the probe", "answered" in probe.get("text", "")
             and "doesn't know" not in probe.get("text", ""), probe.get("text", ""))
        ui.tap(rid="confirm_add")
        if not dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 30):
            raise RuntimeError("re-added app didn't open")
        third = wait_report("storage", count=3)
        step("removal cleared the app's data", not any(third.get("found", {}).values()),
             json.dumps(third.get("found")))
        dev.save_log("ui-storage")

    def settle_offline_screen():
        """For the screenshot: wait for the check to end (last seen shows)."""
        try:
            ui.wait(rid="offline_status", text="Last seen", timeout=20)
        except RuntimeError:
            pass

    def offline_checks(host):
        landing(host, "/storage")
        backend.stop_kith_server("app")
        open_fresh(host)
        started = time.time()
        title = ui.wait(rid="offline_title", timeout=60)
        while "Can't reach" not in title.get("text", "") and time.time() - started < 90:
            time.sleep(0.5)
            title = ui.wait(rid="offline_title", timeout=60)
        shown = time.time() - started
        info["offline_screen_after_s"] = round(shown, 1)
        settle_offline_screen()
        ui.screenshot(out / "offline.png")
        step("offline: can't-reach screen", "Can't reach" in title.get("text", ""),
             f"{title.get('text')!r} after {shown:.0f} s")

        backend.run_kith_server("app")
        restarted = time.time()
        recovered = dev.wait_for_log(r"OFFLINE_RECOVERED", 60)
        took = time.time() - restarted
        gone = recovered and ui.wait(rid="offline_screen", gone=True, timeout=10)
        info["offline_recovered_after_s"] = round(took, 1)
        step("offline: page loads by itself once the server is back",
             recovered and gone and took <= 45, f"after {took:.0f} s")
        dev.save_log("ui-offline")

    def not_paired_checks(host):
        state = out / "serve-app"
        phones = paired_clients(state)
        for phone in phones:
            subprocess.run(["kith", "serve", "remove", "--state", str(state), phone],
                           check=True, capture_output=True)
        # The running server drops removed phones within its 3 s check.
        time.sleep(4)
        open_fresh(host)
        started = time.time()
        title = ui.wait(rid="offline_title", timeout=60)
        while "isn't paired" not in title.get("text", "") and time.time() - started < 60:
            time.sleep(0.5)
            title = ui.wait(rid="offline_title", timeout=60)
        settle_offline_screen()
        ui.screenshot(out / "not-paired.png")
        step("not paired: screen says so", "isn't paired" in title.get("text", ""),
             f"{title.get('text')!r} after {time.time() - started:.0f} s")

        # Its action: paste a new invite; pairing again reopens the window.
        ui.tap(rid="offline_add_invite")
        ui.tap(rid="paste_field")
        ui.type(backend.invite("app"))
        ui.tap(rid="paste_next")
        ui.wait(rid="confirm_dialog")
        ui.tap(rid="confirm_add")
        repaired = dev.wait_for_log(r"APP_PAIRED_AGAIN", 30)
        recovered = dev.wait_for_log(r"OFFLINE_RECOVERED", 45)
        step("not paired: pair again from the screen", repaired and recovered
             and len(paired_clients(state)) == 1,
             "recovered" if recovered else "window didn't recover")
        dev.save_log("ui-not-paired")

    def kill_content():
        """Kills Kith's content processes (GeckoView's `:tab…`), as Android
        does in the background; run-as can, being the app's uid (debug
        builds). Returns how many."""
        out = dev.adb("shell", "ps", "-A", "-o", "PID,NAME")
        pids = [line.split()[0] for line in out.splitlines() if f"{PACKAGE}:tab" in line]
        if pids:
            dev.adb("shell", "run-as", PACKAGE, "kill", "-9", *pids, check=False)
        return len(pids)

    def lifecycle_checks(host):
        """The window keeps its page through what Android does to it: the
        content process killed while the window is open and while it is in
        the background (the session is reopened on its last state), and the
        whole process killed in the background (the window comes back from
        its saved state). Each time the page is the one it was, and still
        follows links. ("Don't keep activities" would be the cheap way to
        recreate just the activity, but `settings put global
        always_finish_activities 1` doesn't take effect without the
        developer options screen.)"""
        landing(host, "/nav?n=1")
        open_fresh(host)
        wait_title("nav:1")

        def follow(page):
            """Taps the page's link to nav:<page>; True once it shows and
            Gecko has collected the session state with it (every 10 s at
            most), which is what a revived window comes back to."""
            dev.adb("logcat", "-c")
            ui.tap_center()
            return bool(dev.wait_for_log(rf"(?m)TITLE nav:{page}\s*$", 20)
                        and dev.wait_for_log(rf"SESSION_STATE host={re.escape(host)} entry={page}/", 20))

        def back_and_working(name, page, how, detail=""):
            """After the window came back (`how`: SESSION_REVIVED or
            SESSION_RESTORED): it shows nav:<page> and follows a link."""
            back = dev.wait_for_log(rf"{how} host={re.escape(host)}(.*)", 30)
            shown = back and dev.wait_for_log(rf"(?m)TITLE nav:{page}\s*$", 30)
            reloaded = f"APP_WINDOW_LOAD {host}" in dev.log()
            ui.screenshot(out / f"lifecycle-{page}.png")
            works = shown and follow(page + 1)
            return step(name, back and shown and works and not reloaded,
                        f"{back.group(0) if back else f'no {how}'}; nav:{page} {'shown' if shown else 'not shown'},"
                        f" link {'works' if works else 'broken'}" + ("; started over" if reloaded else "") + detail)

        if not follow(2):
            raise RuntimeError("nav:2 never showed, or its session state never came")

        # Killed while open: revived at once.
        dev.adb("logcat", "-c")
        killed = kill_content()
        back_and_working("content process killed (window open): page back, working", 2, "SESSION_REVIVED",
                         f"; {killed} content process(es) killed")

        # Killed in the background: revived once the window is back.
        home(clear_log=True)
        time.sleep(1)
        killed = kill_content()
        gone = dev.wait_for_log(rf"CONTENT_GONE host={re.escape(host)}", 10)
        early = "SESSION_REVIVED" in dev.log()
        ui.tap(rid=f"app:{host}", fx=0.2)
        back_and_working("content process killed (in the background): page back on return", 3, "SESSION_REVIVED",
                         f"; {killed} killed, {'gone noticed' if gone else 'never noticed'}"
                         + ("; revived in the background" if early else ""))

        # The process killed in the background (the launcher in front).
        dev.adb("shell", "input", "keyevent", "KEYCODE_HOME")
        time.sleep(2)
        dev.adb("shell", "am", "kill", PACKAGE)
        time.sleep(1)
        dead = not dev.adb("shell", "pidof", PACKAGE, check=False).strip()
        home(clear_log=True)
        ui.tap(rid=f"app:{host}", fx=0.2)
        back_and_working("process killed in the background: restored from its saved state", 4,
                         "SESSION_RESTORED", "" if dead else "; but the process was still alive")
        landing(host, "")
        dev.save_log("ui-lifecycle")

    def set_manifest(host, members):
        """Members the test app merges over its base manifest for `host`
        (replacing earlier ones; None: the base manifest)."""
        req = urllib.request.Request(
            f"http://127.0.0.1:{backend.app_port}/manifest", method="POST",
            data=json.dumps({host: members}).encode(), headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=5).close()

    def entry(host):
        """`host`'s entry in apps.json, or {}."""
        return next((a for a in store() or [] if a["host"] == host), {})

    def icon_dir(host):
        """`ls` of the app's icon directory (an error once it's gone)."""
        return dev.adb("shell", f"run-as {PACKAGE} ls files/icons/{host} 2>&1", check=False)

    def open_from_list(host):
        """Opens `host` from the list: back to its window if it's alive."""
        home(clear_log=True)
        ui.tap(rid=f"app:{host}", fx=0.2)
        if not dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 10):
            raise RuntimeError(f"tapping {host} didn't open it")

    def wait_color(y, want, timeout=10):
        """Screen row `y`'s colour once it is `want` (colours animate in),
        or what it is when the time is up."""
        deadline = time.time() + timeout
        while True:
            got = ui.row_color(y)
            if colors_close(got, want) or time.time() > deadline:
                return got
            time.sleep(0.5)

    def short(host):
        return "app" if host == app_host else "other" if host == other_host else host[:8]

    def chrome_checks():
        """The window's chrome from the manifests: app's bar (minimal-ui)
        and theme colour, other's standalone window, the "Show navigation
        bar" override both ways, and the task labels in Recents."""
        # minimal-ui: the bar, following the page's history.
        landing(app_host, "/nav?n=1")
        landing(other_host, "/nav?n=1")
        open_fresh(app_host)
        bar = ui.wait(rid="chrome_bar")
        titles = [ui.wait_text("bar_title", "nav:1")]
        ui.tap_center()
        titles.append(ui.wait_text("bar_title", "nav:2"))
        ui.tap(rid="bar_back")
        titles.append(ui.wait_text("bar_title", "nav:1"))
        ui.tap(rid="bar_forward")
        titles.append(ui.wait_text("bar_title", "nav:2"))
        log = dev.log()
        step("bar: title follows the page, back and forward",
             titles == ["nav:1", "nav:2", "nav:1", "nav:2"]
             and f"BAR_ACTION host={app_host} action=back" in log
             and f"BAR_ACTION host={app_host} action=forward" in log, " -> ".join(map(str, titles)))

        def gets():
            return len(re.findall(rf"GET /nav\?n=2 host={re.escape(app_host)}", plain_text(backend.app_log)))
        before = gets()
        ui.tap(rid="bar_reload")
        deadline = time.time() + 20
        while gets() <= before and time.time() < deadline:
            time.sleep(0.3)
        step("bar: reload", gets() > before and dev.wait_for_log(
            rf"BAR_ACTION host={re.escape(app_host)} action=reload via=bar", 5),
             f"GET /nav?n=2: {before} -> {gets()}")

        # The status bar area (above the bar) and the bar in theme_color.
        top = bounds(bar)[1]
        info["status_bar_px"] = top
        status = wait_color(top // 2, APP_THEME)
        in_bar = ui.row_color(top + 4)
        ui.screenshot(out / "bar-nav.png")
        step("theme colour: status bar and bar (minimal-ui)",
             colors_close(status, APP_THEME) and colors_close(in_bar, APP_THEME),
             f"status bar {status}, bar {in_bar}, theme_color {APP_THEME}")

        # standalone: no bar; theme_color behind the status bar.
        open_from_list(other_host)
        chrome = dev.wait_for_log(rf"CHROME host={re.escape(other_host)} (.*)", 20)
        wait_title("nav:1")
        time.sleep(1)
        no_bar = not ui.find(ui.dump(), rid="chrome_bar")
        status = wait_color(top // 2, OTHER_THEME)
        ui.screenshot(out / "standalone.png")
        step("standalone: no bar", chrome and "display=standalone bar=false" in chrome.group(1) and no_bar,
             chrome.group(0) if chrome else "no CHROME line")
        step("theme colour: status bar (standalone)", colors_close(status, OTHER_THEME),
             f"status bar {status}, theme_color {OTHER_THEME}")

        # Both windows are alive: their tasks carry the apps' labels.
        labels = {short(w["host"]): w["label"] for w in app_windows(dev) if w["host"]}
        step("recents: task labels", labels.get("app") == "Check app" and labels.get("other") == OTHER_NAME,
             json.dumps(labels))

        # "Show navigation bar" on from the list's menu (long-press) ...
        home(clear_log=True)
        ui.tap(rid=f"app:{other_host}", long=True, fx=0.2)
        toggle = ui.wait(rid="menu_toggle_bar")
        was = toggle.get("checked")
        ui.tap(toggle)
        turned_on = dev.wait_for_log(rf"SHOW_BAR host={re.escape(other_host)} value=true", 10)
        open_from_list(other_host)
        bar = ui.wait(rid="chrome_bar", timeout=10)
        in_bar = wait_color(bounds(bar)[1] + 4, OTHER_THEME)
        ui.screenshot(out / "override.png")
        step("override: bar shown, set from the list's menu",
             was == "false" and turned_on and entry(other_host).get("showBar") is True
             and colors_close(in_bar, OTHER_THEME),
             f"was checked={was}, showBar={entry(other_host).get('showBar')}, bar {in_bar}")

        # ... and off again from the bar's menu.
        ui.tap(rid="bar_menu")
        toggle = ui.wait(rid="menu_toggle_bar")
        was = toggle.get("checked")
        ui.tap(toggle)
        turned_off = dev.wait_for_log(rf"SHOW_BAR host={re.escape(other_host)} value=false", 10)
        try:
            gone = ui.wait(rid="chrome_bar", gone=True, timeout=10)
        except RuntimeError:
            gone = False
        step("override: bar hidden again from the bar's menu",
             was == "true" and turned_off and gone and entry(other_host).get("showBar") is False,
             f"was checked={was}, showBar={entry(other_host).get('showBar')}")
        landing(app_host, "")
        dev.save_log("ui-chrome")

    def launcher_shortcut(label, pages=4):
        """Goes to the launcher's first home page and finds the shortcut
        `label` there or on the next pages (a new shortcut takes the first
        free cell, perhaps on a new page). Returns the node, or None."""
        for _ in range(2):  # the second press scrolls to the first page
            dev.adb("shell", "input", "keyevent", "KEYCODE_HOME")
            time.sleep(1)
        w, h = ui.size()
        for page in range(pages):
            nodes = None
            for _ in range(10):
                if (nodes := ui.dump()) is not None:
                    break
                time.sleep(0.3)
            node = next((n for n in nodes or [] if n.get("text") == label
                         and n.get("package") != PACKAGE), None)
            if node:
                info["shortcut_page"] = page
                return node
            dev.adb("shell", "input", "swipe", str(w * 5 // 6), str(h // 2), str(w // 6), str(h // 2), "300")
            time.sleep(1)
        return None

    def window_opened(host, timeout=20):
        """After a launch: the resumed task, the app whose window it shows
        and the Recents tasks of `host` (exactly that task when right)."""
        deadline = time.time() + timeout
        task, shown = None, None
        while time.time() < deadline:
            if "AppActivity" in ui.focus():
                task = resumed_task(dev)
                shown = next((w["host"] for w in app_windows(dev) if w["task"] == task), None)
                if shown:
                    break
            time.sleep(0.5)
        return task, shown, recent_tasks(dev, host)

    def shortcut_checks():
        """Pinned shortcut from the bar's menu, opening the app from it
        (warm and cold), dynamic shortcuts, and a manifest name change
        reaching the list and the shortcut."""
        open_from_list(app_host)
        ui.wait(rid="chrome_bar")
        ui.tap(rid="bar_menu")
        ui.tap(rid="menu_pin")
        requested = dev.wait_for_log(rf"SHORTCUT_PIN_REQUESTED host={re.escape(app_host)} supported=(\w+)", 10)
        # The launcher asks (the Pixel launcher: a sheet with "Add to home
        # screen"; others: "Add").
        add = None
        deadline = time.time() + 20
        while not add and time.time() < deadline:
            add = next((n for n in ui.dump() or [] if n.get("package") != PACKAGE
                        and n.get("text", "").strip().lower() in ("add", "add to home screen")), None)
            time.sleep(0.3)
        ui.screenshot(out / "pin-dialog.png")
        if add:
            ui.tap(add)
        pinned = None
        deadline = time.time() + 10
        while time.time() < deadline:
            pinned = shortcut(dev, app_host)
            if pinned and "Pin" in pinned["flags"]:
                break
            time.sleep(0.5)
        step("pinned shortcut from the bar's menu",
             requested and requested.group(1) == "true" and add and pinned and "Pin" in pinned["flags"]
             and "shortLabel=Check app," in pinned["text"],
             f"supported={requested and requested.group(1)}, launcher dialog {'shown' if add else 'not found'},"
             f" flags {pinned and pinned['flags']}")

        # Warm: the window is alive; the shortcut returns to its task.
        node = launcher_shortcut("Check app")
        ui.screenshot(out / "launcher-shortcut.png")
        if not node:
            step("shortcut opens the app's task", False, "not found on the launcher")
            return
        dev.adb("logcat", "-c")
        ui.tap(node)
        task, shown, tasks = window_opened(app_host)
        reloaded = "APP_WINDOW_LOAD" in dev.log()
        step("shortcut opens the app's task", shown == app_host and tasks == [task] and not reloaded,
             f"task {task} shows {shown and short(shown)}; app's tasks in Recents {tasks}"
             + ("; reloaded" if reloaded else ""))

        # Cold: no process; the window starts with the cached chrome.
        dev.adb("shell", "am", "force-stop", PACKAGE)
        dev.adb("logcat", "-c")
        node = launcher_shortcut("Check app")
        if node:
            ui.tap(node)
        task, shown, tasks = window_opened(app_host)
        chrome = dev.wait_for_log(rf"CHROME host={re.escape(app_host)} (.*)", 20)
        load = dev.wait_for_log(rf"APP_WINDOW_LOAD {re.escape(app_host)} (\S+)", 30)
        expect = f"display=minimal-ui bar=true source=cache fullscreen=false theme={APP_THEME}"
        step("shortcut, cold start: the app's task, cached chrome and start_url",
             node and shown == app_host and tasks == [task] and chrome and expect in chrome.group(1)
             and load and load.group(1) == f"http://{app_host}/?source=manifest",
             f"task {task} shows {shown and short(shown)}; app's tasks {tasks};"
             f" {chrome.group(1) if chrome else 'no CHROME'}; loaded {load and load.group(1)}")

        flags = {short(h): (shortcut(dev, h) or {}).get("flags") for h in (app_host, other_host)}
        step("dynamic shortcuts for both", all("Dyn" in (f or "") for f in flags.values()), json.dumps(flags))

        # The server renames other: the list and its shortcut follow.
        set_manifest(other_host, {**OTHER_MANIFEST, "name": OTHER_NAME_2, "short_name": OTHER_SHORT_2})
        open_from_list(other_host)
        updated = dev.wait_for_log(rf"SHORTCUT_UPDATED host={re.escape(other_host)}", 30)
        other_shortcut = shortcut(dev, other_host) or {"text": ""}
        home()
        try:
            listed = ui.wait(text=OTHER_NAME_2, timeout=10)
        except RuntimeError:
            listed = False
        step("name change: list and shortcut follow",
             updated and listed and f"shortLabel={OTHER_SHORT_2}," in other_shortcut["text"]
             and f"longLabel={OTHER_NAME_2}," in other_shortcut["text"],
             re.sub(r"\s+", " ", " ".join(re.findall(r"(?:short|long)Label=[^,]*", other_shortcut["text"]))))
        landing(other_host, "")
        dev.save_log("ui-shortcuts")

    def bundle_checks():
        """A signed app from a .kith file (check 12b): opened as from a
        file manager, confirmed, installed and opened; its info; a newer
        file updates the open window, an older one just opens it, a file
        that isn't a bundle is refused; it loads after a restart from the
        store alone; then removed with its files."""
        work = out / "bundle"
        shutil.rmtree(work, ignore_errors=True)
        work.mkdir()
        key = work / "publisher.key"

        def make(version):
            src = work / f"app-{version}"
            shutil.copytree(args.signed_app, src)
            for path in [src, *src.rglob("*")]:
                path.chmod(0o755 if path.is_dir() else 0o644)
            index = src / "index.html"
            index.write_text(index.read_text().replace(
                "<title>Kith signed app check</title>", f"<title>Kith bundle v{version}</title>"))
            signed = json.loads(subprocess.run(
                ["kith", "sign", str(src), "--key", str(key), "--version", str(version)]
                + ([] if key.exists() else ["--new-key"]),
                check=True, capture_output=True, text=True).stdout)
            bundle = work / f"v{version}.kith"
            subprocess.run(["kith", "bundle", str(src), str(bundle)], check=True, capture_output=True)
            return signed["host"], bundle

        def open_file(path):
            """Opens `path` with Kith, as a file manager would (a file://
            URI into the app's cache, which debug builds take)."""
            dev.adb("push", str(path), f"/data/local/tmp/{path.name}")
            dev.adb("shell", "run-as", PACKAGE, "mkdir", "-p", "cache/check")
            dev.adb("shell", "run-as", PACKAGE, "cp", f"/data/local/tmp/{path.name}", f"cache/check/{path.name}")
            dev.adb("shell", shlex.join(["am", "start", "-W", "-a", "android.intent.action.VIEW", "-n", HOME_ACTIVITY,
                                         "-d", f"file:///data/user/0/{PACKAGE}/cache/check/{path.name}"]))

        host, v1 = make(1)
        _, v2 = make(2)
        z32 = host.removesuffix(".alt")
        home(clear_log=True)
        open_file(v1)
        ui.wait(rid="confirm_dialog")
        nodes = ui.dump()
        fp = ui.find(nodes, rid="fingerprint")
        text = (ui.find(nodes, rid="invite_info") or {}).get("text", "")
        ui.screenshot(out / "bundle-confirm.png")
        step("bundle: confirm shows fingerprint, version and files",
             fp and fp["text"] == short_fingerprint(host) and "from a file: version 1, 3 files" in text, text)
        ui.tap(rid="confirm_add")
        opened = dev.wait_for_log(rf"APP_OPEN {re.escape(host)}|ADD_FAILED.*", 60)
        try:
            wait_title("Kith bundle v1", timeout=30)
            loaded = True
        except RuntimeError:
            loaded = False
        ui.screenshot(out / "bundle-app.png")
        copies = dev.adb("shell", f"run-as {PACKAGE} ls cache/bundles", check=False).split()
        saved = next((a for a in store() or [] if a["host"] == host), None)
        step("bundle: installed, opened, saved without a source",
             bool(opened and "APP_OPEN" in opened.group(0) and loaded and not copies
                  and saved and saved["link"] == f"kith://add?app={z32}"),
             f"{opened and opened.group(0)}; loaded {loaded}; copies {copies}; link {saved and saved['link']}")

        home()
        ui.tap(rid=f"menu:{host}")
        ui.tap(rid="menu_info")
        ui.wait(rid="app_info_dialog")
        source = ui.wait_text("info_source", "A file")
        version = ui.wait_text("info_version", "1")
        no_check = ui.find(ui.dump(), rid="check_update") is None
        ui.screenshot(out / "bundle-info.png")
        dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
        step("bundle: info says from a file, version 1, no update check",
             source == "A file" and version == "1" and no_check,
             f"source {source!r}, version {version!r}, check button shown: {not no_check}")

        # The window is open: a newer file updates it.
        dev.adb("logcat", "-c")
        open_file(v2)
        ui.wait(rid="confirm_dialog")
        text = (ui.find(ui.dump(), rid="invite_info") or {}).get("text", "")
        ui.tap(rid="confirm_add")
        try:
            wait_title("Kith bundle v2", timeout=30)
            updated = True
        except RuntimeError:
            updated = False
        log = dev.log()
        step("bundle: a newer file updates the open window",
             updated and "This phone has version 1" in text and f"APP_OPEN {host} reload" in log
             and "BUNDLE_ADDED" in log and "Staged" in log, text)

        # An older file: nothing to install, the app opens.
        home(clear_log=True)
        open_file(v1)
        opened = dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 20)
        step("bundle: an older file just opens the app",
             bool(opened) and "BUNDLE_ADDED" not in dev.log() and "confirm_dialog" not in str(ui.dump()))

        junk = work / "junk.kith"
        junk.write_bytes(b"not a bundle")
        home(clear_log=True)
        open_file(junk)
        error = ui.wait(rid="add_error")
        ui.screenshot(out / "bundle-junk.png")
        ui.tap(text="OK")
        step("bundle: a file that isn't one is refused", "isn't a Kith app" in error.get("text", ""),
             error.get("text", ""))

        # A new process: the app comes from the store alone.
        open_fresh(host)
        try:
            wait_title("Kith bundle v2", timeout=30)
            restarted = True
        except RuntimeError:
            restarted = False
        step("bundle: loads after a restart", restarted and "RESTORE_FAILED" not in dev.log())

        home(clear_log=True)
        ui.tap(rid=f"menu:{host}")
        ui.tap(rid="remove")
        ui.tap(rid="confirm_remove")
        ui.wait(rid=f"app:{host}", gone=True)
        dev.wait_for_log(rf"APP_REMOVED host={re.escape(host)}", 20)
        stored = dev.adb("shell", f"run-as {PACKAGE} ls no_backup/signed", check=False).split()
        step("bundle: removed with its files", z32 not in stored, f"store has {stored}")
        dev.save_log("ui-bundle")

    def update_checks():
        """Signed app updates from a release source (check 12c): GitHub
        Releases' layout (kith.manifest and one .kith file) served on
        loopback and reversed to the phone. Installed from its link; a
        newer release found from app info, offered by the window's bar
        and applied by its Reload; a release whose bundle lags its
        manifest shows as failing in the list and app info; a link with
        another source rescues it; the background job finds the next.
        Updates fetch only the bundle's new entries, by ranges."""
        work = out / "release"
        shutil.rmtree(work, ignore_errors=True)
        root = work / "srv"
        root.mkdir(parents=True)
        key = work / "publisher.key"
        port = free_port()
        mtime = [time.time()]

        def release(version, where, src=None, bundle_of=None):
            """Signs version `version` with source `src` (default: where it
            is) and puts kith.manifest and notes.kith under /<where>/. With
            `bundle_of`, the bundle is that earlier version's (a release
            still uploading)."""
            src = src or f"http://127.0.0.1:{port}/{where}/"
            app = work / f"app-{version}"
            if not app.exists():
                shutil.copytree(args.signed_app, app)
                for path in [app, *app.rglob("*")]:
                    path.chmod(0o755 if path.is_dir() else 0o644)
                index = app / "index.html"
                index.write_text(index.read_text().replace(
                    "<title>Kith signed app check</title>", f"<title>Kith release v{version}</title>"))
                # Large files that don't change, around the page that does.
                for name, seed in (("a.bin", 1), ("z.bin", 2)):
                    (app / name).write_bytes(random.Random(seed).randbytes(200_000))
            signed = json.loads(subprocess.run(
                ["kith", "sign", str(app), "--key", str(key), "--version", str(version),
                 "--src", src, "--bundle", "notes.kith"] + ([] if key.exists() else ["--new-key"]),
                check=True, capture_output=True, text=True).stdout)
            subprocess.run(["kith", "bundle", str(app), str(work / f"v{version}.kith")],
                           check=True, capture_output=True)
            dest = root / where
            dest.mkdir(exist_ok=True)
            shutil.copy(work / f"v{bundle_of or version}.kith", dest / "notes.kith")
            shutil.copy(app / "kith.manifest", dest / "kith.manifest")
            # Last-Modified has whole seconds: never the same twice.
            mtime[0] += 2
            for f in ("notes.kith", "kith.manifest"):
                os.utime(dest / f, (mtime[0], mtime[0]))
            return signed

        served = []  # (path, status, length) of each request

        class Quiet(http.server.SimpleHTTPRequestHandler):
            """Static files, and a single byte range of one with a 206."""

            def log_message(self, *a):
                pass

            def send_head(self):
                path = self.translate_path(self.path)
                asked = re.fullmatch(r"bytes=(\d+)-(\d*)", self.headers.get("Range", ""))
                if not asked or not os.path.isfile(path):
                    head = super().send_head()  # None for a 304 or 404
                    if head is not None and os.path.isfile(path):
                        served.append((self.path, 200, os.path.getsize(path)))
                    return head
                data = Path(path).read_bytes()
                first, last = int(asked[1]), min(int(asked[2] or len(data) - 1), len(data) - 1)
                self.send_response(206)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Range", f"bytes {first}-{last}/{len(data)}")
                self.send_header("Content-Length", str(last - first + 1))
                self.end_headers()
                served.append((self.path, 206, last - first + 1))
                return io.BytesIO(data[first:last + 1])

        server = http.server.ThreadingHTTPServer(
            ("127.0.0.1", port), functools.partial(Quiet, directory=str(root)))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        dev.adb("reverse", f"tcp:{port}", f"tcp:{port}")
        try:
            signed = release(1, "rel")
            host = signed["host"]
            home(clear_log=True)
            dev.adb("shell", shlex.join(["am", "start", "-W", "-a", "android.intent.action.VIEW",
                                         "-d", signed["link"]]))
            ui.wait(rid="confirm_dialog")
            ui.tap(rid="confirm_add")
            opened = dev.wait_for_log(rf"APP_OPEN {re.escape(host)}|ADD_FAILED.*", 60)
            wait_title("Kith release v1", timeout=30)
            step("release: installed from its link", bool(opened and "APP_OPEN" in opened.group(0)),
                 opened.group(0) if opened else "nothing happened")

            whole = [(st, n) for p, st, n in served if p == "/rel/notes.kith"]
            first_size = (root / "rel" / "notes.kith").stat().st_size

            # A new release, found from app info; the open window offers it.
            release(2, "rel")
            home(clear_log=True)
            ui.tap(rid=f"menu:{host}")
            ui.tap(rid="menu_info")
            served.clear()
            ui.tap(rid="check_update")
            said = ui.wait_text("info_update", "Version 2 is ready: reload to use it")
            last = (ui.find(ui.dump(), rid="info_last_check") or {}).get("text", "")
            ui.screenshot(out / "release-info.png")
            dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
            listed = ui.wait_text(f"status:{host}", "Update ready", timeout=10)
            step("release: app info finds version 2; the list says so",
                 said == "Version 2 is ready: reload to use it" and "version 2 downloaded" in last
                 and listed == "Update ready", f"{said!r}; last check {last!r}; list {listed!r}")
            ranged = [(st, n) for p, st, n in served if p == "/rel/notes.kith"]
            size = (root / "rel" / "notes.kith").stat().st_size
            step("release: installed whole, updated by ranges of the new entries",
                 whole == [(200, first_size)] and len(ranged) == 3 and all(st == 206 for st, _ in ranged)
                 and sum(n for _, n in ranged) < size / 2,
                 f"install {whole}; update {ranged} of {size} bytes")
            open_from_list(host)
            ui.wait(rid="update_bar")
            ui.screenshot(out / "release-bar.png")
            ui.tap(rid="update_reload")
            wait_title("Kith release v2", timeout=30)
            gone = ui.wait(rid="update_bar", gone=True, timeout=10)
            step("release: the window's bar reloads into version 2",
                 gone is not False and f"UPDATE_BAR host={host} version=2" in dev.log())

            # A release whose bundle is still the old one (still uploading):
            # app info says why, but the list doesn't call it failing yet.
            release(3, "rel", bundle_of=2)
            home(clear_log=True)
            ui.tap(rid="home_menu")
            ui.tap(rid="menu_check_all")
            ui.tap(rid=f"menu:{host}")
            ui.tap(rid="menu_info")
            last = ""
            deadline = time.time() + 30
            while "isn't complete yet" not in last and time.time() < deadline:
                last = (ui.find(ui.dump(), rid="info_last_check") or {}).get("text", "")
                time.sleep(0.3)
            detail = (ui.find(ui.dump(), rid="info_check_detail") or {}).get("text", "")
            ui.screenshot(out / "release-failing.png")
            dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
            ui.wait(rid="home_menu")
            listed = (ui.find(ui.dump(), rid=f"status:{host}") or {}).get("text", "")
            step("release: an incomplete release isn't failing yet; app info says why",
                 "Updates failing" not in listed and "isn't complete yet" in last and "notes.kith" in detail,
                 f"list {listed!r}; last check {last!r}; details {detail!r}")

            # The escape hatch: the publisher moved; a link with the new
            # source updates the app from there.
            moved = release(3, "new")
            dev.adb("logcat", "-c")
            dev.adb("shell", shlex.join(["am", "start", "-W", "-a", "android.intent.action.VIEW",
                                         "-d", moved["link"]]))
            ui.wait(rid="confirm_dialog")
            text = (ui.find(ui.dump(), rid="invite_info") or {}).get("text", "")
            ui.tap(rid="confirm_add")
            wait_title("Kith release v3", timeout=60)
            saved = next((a for a in store() or [] if a["host"] == host), {})
            step("release: a link with another source updates from there",
                 "from now on" in text and f"APP_OPEN {host} reload" in dev.log()
                 and "%2Fnew%2F" in saved.get("link", ""), f"{text!r}; saved {saved.get('link')}")

            # The background job: scheduled while a signed app is saved,
            # daily on an unmetered network and not on low battery. Run
            # once now in a process of its own (WorkManager won't run the
            # periodic job early), it downloads the next release without
            # starting GeckoView.
            release(4, "new")
            jobs = dev.adb("shell", "dumpsys", "jobscheduler")
            job = re.search(rf"JOB \S+: \S+ \S*{re.escape(PACKAGE)}/androidx\.work\S*\n(?:.*\n){{0,12}}?"
                            r".*batteryNotLow=true(?:.*\n){0,4}?.*NOT_METERED", jobs)
            dev.adb("shell", "am", "force-stop", PACKAGE)
            dev.adb("logcat", "-c")
            dev.adb("shell", "am", "broadcast", "-f", "32", "-n", f"{PACKAGE}/.RunUpdatesReceiver")
            ran = dev.wait_for_log(r"UPDATE_WORK checked=(\d+)", 60)
            log = dev.log()
            staged = re.search(rf"UPDATE_CHECK {re.escape(host)} Staged\(version=4\)", log)
            step("release: the background job downloads the next release, without GeckoView",
                 bool(job and ran and ran.group(1) == "1" and staged and "extension installed" not in log),
                 f"job scheduled: {bool(job)}; {ran and ran.group(0)}; staged {bool(staged)}")
            # ...and applies at the next page load.
            open_from_list(host)
            wait_title("Kith release v4", timeout=30)

            home(clear_log=True)
            ui.tap(rid=f"menu:{host}")
            ui.tap(rid="remove")
            ui.tap(rid="confirm_remove")
            ui.wait(rid=f"app:{host}", gone=True)
            dev.save_log("ui-release")
        finally:
            server.shutdown()
            dev.adb("reverse", "--remove", f"tcp:{port}", check=False)

    def removed_checks():
        """After removing app: its shortcuts, icons and the removed screen."""
        pinned = shortcut(dev, app_host)
        step("removal: pinned shortcut disabled, dynamic gone",
             pinned and pinned["flags"].startswith("Dis") and "Dyn" not in pinned["flags"]
             and "disabledMessage=Removed from Kith" in pinned["text"],
             f"flags {pinned and pinned['flags']}")
        listing = icon_dir(app_host)
        step("removal: icons deleted", "No such file" in listing, listing.strip()[:120])
        # A disabled pinned shortcut doesn't launch (the launcher says
        # why), so the debug build's exported alias opens the window.
        dev.adb("shell", shlex.join(["am", "start", "-W", "-n", DEBUG_APP_WINDOW,
                                     "-d", f"kith-app://{app_host}"]))
        ui.wait(rid="removed_screen")
        ui.screenshot(out / "removed.png")
        ui.tap(rid="removed_open_list")
        ui.wait(rid=f"app:{other_host}")
        step("removed screen; Open Kith shows the list",
             f"APP_REMOVED_SCREEN host={app_host}" in dev.log() and "HomeActivity" in ui.focus()
             and f"APP_WINDOW_LOAD {app_host}" not in dev.log())

    with Backend(out) as backend:
        app_host, other_host = backend.host_list
        app_link, other_link = backend.link_list
        app_url = f"http://{app_host}/?other={other_host}"
        # The app window opens /; the test app redirects to the page with
        # the other origin for the cross-origin checks.
        req = urllib.request.Request(
            f"http://127.0.0.1:{backend.app_port}/other-hosts", method="POST",
            data=json.dumps({app_host: other_host, other_host: app_host}).encode(),
            headers={"Content-Type": "application/json"})
        urllib.request.urlopen(req, timeout=5).close()
        set_manifest(other_host, OTHER_MANIFEST)
        print(f"device: {model}; UI check")
        try:
            # 1. Empty list.
            home(clear_log=True, stop=True)
            ui.wait(rid="empty_state")
            ui.screenshot(out / "list-empty.png")
            step("empty state", True)

            # 1b. About Kith from the list's menu: version, Kith's licence,
            # the open source licences and one of their texts.
            ui.tap(rid="home_menu")
            ui.tap(rid="menu_about")
            version = ui.wait(rid="about_version").get("text", "")
            installed = re.search(r"versionName=(\S+)", dev.adb("shell", "dumpsys", "package", PACKAGE))
            ui.tap(rid="about_license")
            mit = ui.wait(text="Permission is hereby granted")
            dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
            ui.tap(rid="about_licences")
            nodes = ui.dump() if ui.wait(text="Android libraries") else None
            first = next((n for n in nodes or [] if " · Apache-2.0" in n.get("text", "")), None)
            ui.tap(first)
            apache = ui.wait(text="Apache License Version 2.0")
            ui.screenshot(out / "about-licence.png")
            for _ in range(3):
                dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
                time.sleep(0.3)
            ui.wait(rid="empty_state")
            step("about: version, licence, open source licences",
                 bool(installed and version == f"Version {installed.group(1)}" and mit and first and apache),
                 f"{version!r}, installed {installed and installed.group(1)}")

            # 2. Add the other app by pasting its link (after a typo).
            ui.tap(rid="add_app")
            ui.tap(rid="paste_field")
            ui.type("kith-nonsense")
            ui.tap(rid="paste_next")
            error = ui.wait(rid="add_error")
            step("invalid link explained", "isn't a Kith link" in error.get("text", ""),
                 error.get("text", ""))
            ui.tap(rid="paste_field")
            dev.adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
            dev.adb("shell", "input", "keyevent", *(["KEYCODE_DEL"] * len("kith-nonsense")))
            ui.type(other_link)
            ui.tap(rid="paste_next")
            ui.wait(rid="confirm_dialog")
            ui.tap(rid="confirm_add")
            opened = dev.wait_for_log(rf"APP_OPEN {re.escape(other_host)}|ADD_FAILED.*", 60)
            step("add by paste", opened and "APP_OPEN" in opened.group(0),
                 opened.group(0) if opened else "nothing happened")

            # 3. Add the app through a kith://add VIEW intent; rename it.
            before = results_count()
            dev.adb("shell", shlex.join(["am", "start", "-W", "-a", "android.intent.action.VIEW",
                                         "-d", app_link]))
            ui.wait(rid="confirm_dialog")
            nodes = ui.dump()
            fp = ui.find(nodes, rid="fingerprint")
            invite = ui.find(nodes, rid="invite_info")
            step("confirm shows fingerprint and invite",
                 fp and fp["text"] == short_fingerprint(app_host)
                 and invite and "Has an invite" in invite["text"],
                 f"fingerprint {fp and fp['text']}, expected {short_fingerprint(app_host)}")
            ui.tap(rid="name_field")
            dev.adb("shell", "input", "keyevent", "KEYCODE_MOVE_END")
            dev.adb("shell", "input", "keyevent", *(["KEYCODE_DEL"] * 20))
            ui.type("Check app")
            ui.wait(text="Check app")
            ui.screenshot(out / "confirm.png")
            ui.tap(rid="confirm_add")
            opened = dev.wait_for_log(rf"APP_OPEN {re.escape(app_host)}|ADD_FAILED.*", 60)
            step("add by kith://add link", opened and "APP_OPEN" in opened.group(0),
                 opened.group(0) if opened else "nothing happened")
            page = wait_for_page(app_url, before, args.timeout)
            ui.screenshot(out / "app.png")
            page_checks("page checks (first open)", page)
            dev.save_log("ui-add")
            stats = tunnel_stats(dev.log())
            if stats["times"]:
                info["first_open_connect_ms"] = stats["times"]
            clients = paired_clients(out / "serve-app")
            info["paired_clients"] = clients

            # 4. Back at the start of the app's history shows the list;
            # opening the app again returns to its task (no new load).
            loads = dev.log().count(f"APP_WINDOW_LOAD {app_host}")
            dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
            ui.wait(rid=f"app:{app_host}")
            ui.tap(rid=f"app:{app_host}", fx=0.2)
            ui.wait(rid=f"app:{app_host}", gone=True)
            focus = dev.adb("shell", "dumpsys window | grep mCurrentFocus")
            step("back shows the list; reopening keeps the window",
                 "AppActivity" in focus and dev.log().count(f"APP_WINDOW_LOAD {app_host}") == loads,
                 focus.strip())

            # Both on the list; stored without invites.
            home()
            ui.wait(rid=f"app:{app_host}")
            nodes = ui.dump()
            listed = [h for h in (app_host, other_host) if ui.find(nodes, rid=f"app:{h}")]
            step("both apps listed", len(listed) == 2 and ui.find(nodes, text="Check app"),
                 f"listed {len(listed)}")
            ui.screenshot(out / "list.png")
            saved = store() or []
            step("store: both apps, no invites",
                 {a["host"] for a in saved} == {app_host, other_host}
                 and not any("invite" in a["link"] for a in saved),
                 json.dumps([{k: a[k] for k in ("host", "name")} for a in saved]))

            # The manifests (each window loaded once): other's name, both
            # icons; cached in the store, icon files saved.
            deadline = time.time() + 30
            while True:
                nodes = ui.dump() or []
                icons = {short(h): (ui.find(nodes, rid=f"icon:{h}") or {}).get("content-desc")
                         for h in (app_host, other_host)}
                named = ui.find(nodes, text=OTHER_NAME)
                if named and set(icons.values()) == {"manifest icon"} or time.time() > deadline:
                    break
                time.sleep(0.5)
            ui.screenshot(out / "list-manifest.png")
            step("list: manifest name and icons", named and set(icons.values()) == {"manifest icon"},
                 f"other listed as {OTHER_NAME!r}: {bool(named)}; icons {json.dumps(icons)}")
            cached = {short(h): entry(h).get("manifest") or {} for h in (app_host, other_host)}
            step("store: cached manifests",
                 cached["app"].get("name") == "Kith Check" and cached["app"].get("display") == "minimal-ui"
                 and cached["app"].get("startUrl") == f"http://{app_host}/?source=manifest"
                 and cached["app"].get("themeColor") == APP_THEME
                 and cached["other"].get("name") == OTHER_NAME and cached["other"].get("display") == "standalone"
                 and cached["other"].get("themeColor") == OTHER_THEME,
                 json.dumps({k: {f: m.get(f) for f in ("name", "display", "themeColor")}
                             for k, m in cached.items()}))
            files = {short(h): icon_dir(h).split() for h in (app_host, other_host)}
            step("icon files saved",
                 all(any(f.startswith("any-") for f in fs) and any(f.startswith("maskable-") for f in fs)
                     for fs in files.values()),
                 json.dumps(files))

            # 5. Restart the app; open the saved app without a new invite.
            dev.adb("shell", "am", "force-stop", PACKAGE)
            home(clear_log=True)
            restored = dev.wait_for_log(r"APPS_RESTORED (\d+)/(\d+)", 30)
            step("restored after restart", restored and restored.group(1) == restored.group(2) == "2",
                 restored.group(0) if restored else "no APPS_RESTORED")
            before = results_count()
            ui.tap(rid=f"app:{app_host}", fx=0.2)
            page = wait_for_page(app_url, before, args.timeout)
            page_checks("page checks (after restart, no invite)", page)
            ui.screenshot(out / "app-reopened.png")
            dev.save_log("ui-reopen")
            stats = tunnel_stats(dev.log())
            if stats["times"]:
                info["reopen_connect_ms"] = stats["times"]
            after = paired_clients(out / "serve-app")
            step("server: same single paired phone", len(after) == 1 and after == clients,
                 f"before {clients}, after {after}")

            # 6. Chrome from the manifests: bar, standalone, override,
            # theme colour, Recents labels.
            chrome_checks()

            # 7. Shortcuts: pinned (and opened from the launcher), dynamic,
            # following a name change.
            shortcut_checks()

            # 8. Web dialogs, answered through the native UI.
            dialog_checks(app_host)

            # 9. The window keeps its page when its content process, the
            # activity or the whole process is killed.
            lifecycle_checks(app_host)

            # 10. Site data: it persists, and removing the app clears it.
            storage_checks(other_host, other_link)

            # 11. Offline: the server stops, then comes back.
            offline_checks(app_host)

            # 12. Not paired: the server removed this phone; pair again from
            # the screen's action.
            not_paired_checks(app_host)

            # 12b. A signed app from a .kith file.
            bundle_checks()

            # 12c. Signed app updates from a release source.
            update_checks()

            # 13. Remove both (menu and long-press); app's shortcuts, icons
            # and window after removal.
            home(clear_log=True)
            ui.tap(rid=f"menu:{app_host}")
            ui.tap(rid="remove")
            ui.tap(rid="confirm_remove")
            ui.wait(rid=f"app:{app_host}", gone=True)
            if not dev.wait_for_log(rf"APP_REMOVED host={re.escape(app_host)}", 20):
                raise RuntimeError("removal never finished")
            removed_checks()
            ui.tap(rid=f"app:{other_host}", long=True, fx=0.2)
            ui.tap(rid="remove")
            ui.tap(rid="confirm_remove")
            ui.wait(rid="empty_state")
            deadline = time.time() + 10
            while dev.log().count("APP_REMOVED host=") < 2 and time.time() < deadline:
                time.sleep(0.3)
            step("both removed, list empty", dev.log().count("APP_REMOVED host=") == 2)
            step("store empty", store() == [], json.dumps(store()))
            configs = [json.loads(m) for m in re.findall(r"CONFIGURED (\{.*\})", dev.log())]
            step("allowlist empty", configs and configs[-1].get("ok") and not allowlist_of(configs[-1]),
                 json.dumps(configs[-1]["prefs"]) if configs else "no config")
            ui.screenshot(out / "list-removed.png")
            dev.save_log("ui-remove")
        except Exception as e:
            ui.screenshot(out / "failure.png")
            dev.save_log("ui-failure")
            checks.append(check("UI flow", False, str(e)))
            print(f"  FAIL  {e}")
        finally:
            dev.adb("shell", "setprop", "debug.kith.file_prompt", "''", check=False)
            dev.adb("shell", "svc", "power", "stayon", "false", check=False)

    passed = sum(c["ok"] for c in checks)
    print(f"\n{passed}/{len(checks)} UI steps passed. Logs and screenshots in {out}")
    (out / "results.json").write_text(json.dumps({"mode": "device-ui", "model": model, **info,
                                                  "checks": checks}, indent=2))
    return 0 if passed == len(checks) else 1


# --- device network (connection status) ----------------------------------------


def default_network(dev):
    """The device's default network: "WIFI", "MOBILE" (or what
    `dumpsys connectivity` calls it), or None."""
    dump = dev.adb("shell", "dumpsys", "connectivity")
    m = re.search(r"Active default network: (\d+)", dump)
    if not m:
        return None
    kind = re.search(rf"NetworkAgentInfo\{{network\{{{m.group(1)}\}}.*?ni\{{(\w+)", dump)
    return kind.group(1) if kind else "?"


def restore_network(dev, wait=30):
    """Airplane mode off, Wi-Fi and mobile data on; then waits for Wi-Fi
    to be the default network again (or `wait` seconds)."""
    dev.adb("shell", "cmd", "connectivity", "airplane-mode", "disable", check=False)
    dev.adb("shell", "svc", "wifi", "enable", check=False)
    dev.adb("shell", "svc", "data", "enable", check=False)
    deadline = time.time() + wait
    while default_network(dev) != "WIFI" and time.time() < deadline:
        time.sleep(0.5)
    return default_network(dev)


def run_network(args, out):
    """Connection status under network trouble, with two apps that poll
    their server every 500 ms (`/poll`): app (minimal-ui: the bar) and
    other (standalone). In turn: other's server killed (the pill, the
    sheet, a reload failing fast to the offline screen with last seen, the
    list's statuses), restarted (the window recovers by itself), airplane
    mode on and off, Wi-Fi off with mobile data on and back (the stall a
    path change causes), Kith restarted (the first connection direct, from
    remembered addresses), and the phone removed from app's server (not
    paired, without a dial per load). Wi-Fi, data and airplane mode are
    restored at the end, also on failure."""
    dev = Device(args.serial, out)
    ui = Ui(dev)
    model = dev.adb("shell", "getprop", "ro.product.model").strip()
    if not model:
        raise RuntimeError("no device (check `adb devices`)")
    dev.adb("shell", "pm", "clear", PACKAGE)
    dev.adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
    dev.adb("shell", "wm", "dismiss-keyguard", check=False)
    dev.adb("shell", "svc", "power", "stayon", "usb", check=False)
    network = restore_network(dev)
    if network != "WIFI":
        raise RuntimeError(f"default network is {network}, not Wi-Fi")
    checks, timings = [], {}

    def step(name, ok, detail=""):
        checks.append(check(name, ok, detail))
        print(f"  {'PASS' if ok else 'FAIL'}  {name}  {detail}")
        return ok

    def home():
        dev.adb("shell", shlex.join(["am", "start", "-W", "-n", HOME_ACTIVITY]))

    def open_from_list(host):
        """Back to `host`'s window (or a new one) from the list."""
        home()
        for _ in range(3):
            dev.adb("logcat", "-c")
            ui.tap(rid=f"app:{host}", fx=0.2)
            if dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 5):
                break
        else:
            raise RuntimeError(f"tapping {host} didn't open it")
        deadline = time.time() + 10
        while "AppActivity" not in ui.focus() and time.time() < deadline:
            time.sleep(0.3)

    def add(link, host):
        dev.adb("shell", shlex.join(["am", "start", "-W", "-a", "android.intent.action.VIEW", "-d", link]))
        ui.tap(rid="confirm_add")
        if not dev.wait_for_log(rf"APP_OPEN {re.escape(host)}", 60):
            raise RuntimeError(f"adding {host} didn't open it")

    def ticks(host, since=0):
        """When `host`'s polls reached the test app (seconds, the host's
        clock), from `since` on."""
        return [t / 1000 for t in testapp(backend, "/ticks").get(host, []) if t / 1000 >= since]

    def wait_ticks(host, since, timeout):
        """The first poll of `host` after `since`, or None."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            if got := ticks(host, since):
                return got[0]
            time.sleep(0.3)
        return None

    def longest_gap(host, start, end):
        """The longest time between polls of `host` arriving in [start,
        end] (counting from `start`), and when it began."""
        times = [start] + ticks(host, start)
        times = [t for t in times if t <= end]
        gaps = [(b - a, a) for a, b in zip(times, times[1:])]
        return max(gaps) if gaps else (end - start, start)

    def wait_line(pattern, timeout=30):
        """The first logcat line matching `pattern`, and how long it took."""
        started = time.time()
        m = dev.wait_for_log(pattern, timeout)
        return m, time.time() - started

    def kith_report(host, done, timeout):
        """The newest /poll report from `host` (its window.kith log) once
        `done(log)` holds, or None."""
        deadline = time.time() + timeout
        while time.time() < deadline:
            got = [r for r in testapp(backend, "/reports/kith") if r.get("host") == host]
            if got and done(got[-1]["log"]):
                return got[-1]
            time.sleep(1)
        return None

    def pill(host, problem, timeout):
        """Waits for the window's pill to show `problem` (a regex:
        reconnecting, offline, not_paired, none); returns the seconds it
        took, or None."""
        started = time.time()
        if dev.wait_for_log(rf"STATUS_PILL host={re.escape(host)} problem=(?:{problem})\b", timeout):
            return time.time() - started
        return None

    with Backend(out) as backend:
        app_host, other_host = backend.host_list
        app_link, other_link = backend.link_list
        for host in (app_host, other_host):
            testapp(backend, "/landing", {host: "/poll"})
        testapp(backend, "/manifest", {other_host: {"display": "standalone", "name": "Kith Other",
                                                    "theme_color": "#0d47a1", "background_color": "#e3f2fd"}})
        print(f"device: {model}; network check")
        try:
            # Both apps, each polling in its own window.
            dev.adb("logcat", "-c")
            dev.adb("shell", shlex.join(["am", "start", "-S", "-W", "-n", HOME_ACTIVITY]))
            started = time.time()
            add(other_link, other_host)
            add(app_link, app_host)
            step("both apps added and polling",
                 wait_ticks(other_host, started, 60) and wait_ticks(app_host, started, 60))
            home()
            for host in (app_host, other_host):
                ui.wait(rid=f"status:{host}", text="Connected", timeout=20)
            ui.screenshot(out / "list-connected.png")
            # All is well: the list's menu (long-press) has Connection, which
            # opens the (standalone) window with its sheet.
            ui.tap(rid=f"app:{other_host}", long=True, fx=0.2)
            ui.tap(rid="menu_connection")
            title = ui.wait(rid="status_title", timeout=20)
            path = ui.find(ui.dump(), rid="status_path") or {}
            ui.screenshot(out / "sheet-connected.png")
            step("sheet when all is well: from the list's menu, connected and how",
                 title.get("text") == "Connected" and re.fullmatch(r"(Direct|Relayed) · \d+ ms", path.get("text", "")),
                 f"{title.get('text')!r}, {path.get('text')!r}")
            dev.adb("shell", "input", "keyevent", "KEYCODE_BACK")
            ui.wait(rid="status_sheet", gone=True, timeout=10)
            dev.save_log("net-setup")

            # 1. Server killed: other (standalone, no bar) while it polls.
            open_from_list(other_host)
            time.sleep(3)
            dev.adb("logcat", "-c")
            killed = time.time()
            backend.kill_kith_server("other")
            first = pill(other_host, "reconnecting|offline", 30)
            timings["kill_pill_s"] = first and round(first, 1)
            step("killed: pill within 15 s", first is not None and first <= 15, f"after {first and round(first, 1)} s")
            offline = pill(other_host, "offline", 40)
            timings["kill_offline_s"] = offline and round(time.time() - killed, 1)
            node = ui.wait(rid="status_pill_text", text="Offline", timeout=10)
            ui.screenshot(out / "pill-standalone.png")
            step("killed: pill says offline, last seen", "last seen" in node.get("text", ""),
                 f"{node.get('text')!r} {timings['kill_offline_s']} s after the kill")
            ui.tap(rid="status_pill")
            title = ui.wait(rid="status_title")
            nodes = ui.dump()
            menu = [t for t in ("menu_info", "menu_toggle_bar", "menu_pin", "menu_clear", "remove")
                    if ui.find(nodes, rid=t)]
            ui.screenshot(out / "sheet-standalone.png")
            step("sheet: offline, last seen, the app's menu (standalone)",
                 title.get("text") == "Offline" and ui.find(nodes, rid="status_last_seen") and len(menu) == 5,
                 f"title {title.get('text')!r}, menu items {len(menu)}/5")
            dev.adb("logcat", "-c")
            tapped = time.time()
            ui.tap(rid="status_reload")
            shown, _ = wait_line(rf"OFFLINE_SHOWN {re.escape(other_host)}", timeout=20)
            fail_s = time.time() - tapped
            timings["kill_reload_fails_s"] = round(fail_s, 1)
            screen = ui.wait(rid="offline_title", timeout=10)
            status = ui.wait(rid="offline_status", text="Last seen", timeout=10)
            ui.screenshot(out / "offline-last-seen.png")
            step("killed: a reload fails fast to the offline screen",
                 shown and fail_s <= 5 and "Can't reach" in screen.get("text", ""),
                 f"{screen.get('text')!r}, {status.get('text')!r}, {fail_s:.1f} s after tapping Reload")
            home()
            other_status = ui.wait(rid=f"status:{other_host}", text="Offline", timeout=10)
            app_status = ui.wait(rid=f"status:{app_host}", text="Connected", timeout=10)
            ui.screenshot(out / "list-statuses.png")
            step("list: offline with last seen, connected",
                 "last seen" in other_status.get("text", ""),
                 f"other {other_status.get('text')!r}, app {app_status.get('text')!r}")
            dev.save_log("net-killed")

            # 2. Server back with the same state: the window reloads by itself.
            # Back in the foreground, the window dials once (a retry); the
            # server returns after that, so the tunnel's background
            # dialling has to find it.
            open_from_list(other_host)
            dev.wait_for_log(rf"RETRY {re.escape(other_host)} unreachable", 25)
            restarted = time.time()
            backend.run_kith_server("other")
            recovered, _ = wait_line(rf"OFFLINE_RECOVERED {re.escape(other_host)}", timeout=60)
            took = time.time() - restarted
            timings["restart_recovered_s"] = round(took, 1)
            polled = wait_ticks(other_host, restarted, 10)
            # The pill hid behind the offline screen; it must not come back.
            time.sleep(PROBLEM_DELAY + 0.5)
            gone = not ui.find(ui.dump(), rid="status_pill")
            step("restarted: the window recovers by itself within 40 s, no pill",
                 recovered and took <= 40 and polled and gone, f"after {took:.1f} s")
            dev.save_log("net-restarted")

            # 3. Airplane mode, with app (minimal-ui: the bar) polling.
            open_from_list(app_host)
            time.sleep(3)
            dev.adb("logcat", "-c")
            off = time.time()
            dev.adb("shell", "cmd", "connectivity", "airplane-mode", "enable")
            first = pill(app_host, "reconnecting|offline", 30)
            timings["airplane_pill_s"] = first and round(first, 1)
            dot = ui.wait(rid="bar_status_dot", timeout=10)
            ui.screenshot(out / "pill-bar.png")
            step("airplane mode: pill and the bar's dot within 15 s", first is not None and first <= 15 and dot,
                 f"after {first and round(first, 1)} s")
            time.sleep(max(0, off + 20 - time.time()))
            ui.screenshot(out / "pill-airplane.png")
            on = time.time()
            dev.adb("shell", "cmd", "connectivity", "airplane-mode", "disable")
            gone = pill(app_host, "none", 60)
            polled = wait_ticks(app_host, on, 60)
            timings["airplane_back_s"] = polled and round(polled - on, 1)
            timings["airplane_pill_gone_s"] = gone and round(time.time() - on, 1)
            step("airplane mode off: polls again and the pill goes within 30 s",
                 polled and polled - on <= 30 and gone is not None,
                 f"first poll {polled and round(polled - on, 1)} s after, pill gone")
            dev.save_log("net-airplane")

            # 4. Wi-Fi off, mobile data on: a new path; then Wi-Fi again.
            restore_network(dev)
            time.sleep(5)
            for change, command in (("off", "disable"), ("on", "enable")):
                dev.adb("logcat", "-c")
                start = time.time()
                dev.adb("shell", "svc", "wifi", command)
                time.sleep(20)
                gap, at = longest_gap(app_host, start, time.time())
                net = default_network(dev)
                after = ticks(app_host, start + 15)
                log = dev.log()
                showed = re.findall(rf"STATUS_PILL host={re.escape(app_host)} problem=(\w+)", log)
                # iroh 1.3 sometimes can't rebind its UDP socket after the
                # change (EADDRINUSE); that endpoint then stays deaf until
                # the next major change. Named here, so a failure says why.
                rebind = "; iroh failed to rebind (AddrInUse)" if "failed to rebind" in log else ""
                timings[f"wifi_{change}_stall_s"] = round(gap, 1)
                # A path that dies under a keep-alive stream (no new stream
                # to go unanswered) is noticed by the 8 s silence watcher,
                # then dialled again.
                step(f"Wi-Fi {change}: longest stall under 12 s, polling again",
                     gap <= 12 and len(after) >= 5,
                     f"stall {gap:.1f} s from {at - start:+.1f} s; default network {net};"
                     f" pill {showed or 'not shown'}{rebind}")
                dev.save_log(f"net-wifi-{change}")

            # 5. Kith restarted: the first connection is direct at once.
            restore_network(dev)
            dev.adb("shell", "am", "force-stop", PACKAGE)
            addrs = dev.adb("shell", "run-as", PACKAGE, "cat", "no_backup/direct-addrs", check=False)
            saved = json.loads(dev.adb("shell", "run-as", PACKAGE, "cat", "files/apps.json"))["apps"]
            seen = {"app" if a["host"] == app_host else "other": a.get("lastSeen") for a in saved}
            open_from_list(app_host)
            m = dev.wait_for_log(rf"remote={short_id(app_host)}\S* connect_ms=(\d+) path=(\w+)", 30)
            timings["restart_connect_ms"] = m and int(m.group(1))
            step("Kith restarted: first connection direct, quickly (remembered addresses)",
                 m and m.group(2) == "direct" and int(m.group(1)) <= 300 and app_host.removesuffix(".alt") in addrs,
                 f"connect_ms={m and m.group(1)} path={m and m.group(2)}; "
                 f"{len(addrs.splitlines())} line(s) in direct-addrs")
            step("last seen saved on the list", all(seen.values()), json.dumps(seen))
            dev.save_log("net-restart-kith")

            # 6. What the page sees (window.kith, web/kith.d.ts), recorded by
            # /poll: connected at load; app's server killed and restarted
            # gives `offline`, then `online` on a new connection, with a
            # `change` for each state.
            testapp(backend, "/reports/kith", method="DELETE")
            ui.tap(rid="bar_reload")
            loaded = kith_report(app_host, lambda log: log, timeout=30)
            first = loaded["log"][0] if loaded else {}
            step("window.kith at load: connected, with a path",
                 first.get("kith") and first.get("state") == "connected" and first.get("path") in ("direct", "relay")
                 and isinstance(first.get("generation"), int) and first["generation"] >= 1, json.dumps(first))
            dev.adb("logcat", "-c")
            killed = time.time()
            backend.kill_kith_server("app")
            down = pill(app_host, "offline", 40)
            backend.run_kith_server("app")
            up = pill(app_host, "none", 60)
            timings["kith_api_down_s"] = down and round(time.time() - killed, 1)
            back = kith_report(app_host, lambda log: any(e["event"] == "online" for e in log)
                               and loaded and log[0] == first, timeout=30)
            log = back["log"] if back else []
            events = [e["event"] for e in log]
            changes = [e["state"] for e in log if e["event"] == "change"]
            offline_at = events.index("offline") if "offline" in events else None
            online_at = events.index("online") if "online" in events else None
            final = log[-1] if log else {}
            detail = (f"events {' '.join(events)}; states at change: {' '.join(changes)};"
                      f" generation {first.get('generation')} -> {final.get('generation')}")
            step("window.kith: offline, then online on a new connection, change for each",
                 down is not None and up is not None and offline_at is not None and online_at is not None
                 and offline_at < online_at and log[online_at]["state"] == "connected"
                 and "unreachable" in changes and changes[-1] == "connected"
                 and final.get("generation", 0) > first.get("generation", 0), detail)
            dev.save_log("net-kith-api")

            # 7. Not paired: app's server removes this phone.
            wait_ticks(app_host, time.time(), 30)
            dev.adb("logcat", "-c")
            removed = time.time()
            state = out / "serve-app"
            for phone in paired_clients(state):
                subprocess.run(["kith", "serve", "remove", "--state", str(state), phone],
                               check=True, capture_output=True)
            shown = pill(app_host, "not_paired", 20)
            timings["not_paired_pill_s"] = shown and round(time.time() - removed, 1)
            node = ui.wait(rid="status_pill_text", text="Not paired", timeout=10)
            ui.screenshot(out / "pill-not-paired.png")
            step("not paired: pill within 10 s", shown is not None and time.time() - removed <= 12 and node,
                 f"after {timings['not_paired_pill_s']} s")
            # The page keeps polling (each poll a load that fails at once);
            # then a reload of the page itself.
            time.sleep(10)
            ui.tap(rid="bar_reload")
            screen = ui.wait(rid="offline_title", text="isn't paired", timeout=10)
            ui.screenshot(out / "offline-not-paired.png")
            time.sleep(5)
            log = dev.log()
            failed = len(re.findall(rf"CONNECT failed.*{re.escape(app_host)}|{re.escape(app_host)}.*CONNECT failed", log))
            dials = len(re.findall(rf"remote={short_id(app_host)}\S* hints=\d+ dialling", log))
            server = plain_text(out / "serve-app.log")
            timings["not_paired_loads"], timings["not_paired_dials"] = failed, dials
            step("not paired: loads fail at once, without a dial each",
                 screen and failed >= 5 and dials <= 1,
                 f"{failed} failed loads, {dials} dial(s) in the tunnel log;"
                 f" server: {server.count('not paired, closing')} refused connection(s) in all")
            dev.save_log("net-not-paired")
        except Exception as e:
            ui.screenshot(out / "failure.png")
            dev.save_log("net-failure")
            checks.append(check("network flow", False, str(e)))
            print(f"  FAIL  {e}")
        finally:
            network = restore_network(dev)
            dev.adb("shell", "svc", "power", "stayon", "false", check=False)
            print(f"network restored: default {network}")

    passed = sum(c["ok"] for c in checks)
    print(f"\n{passed}/{len(checks)} network steps passed. Timings: {json.dumps(timings)}")
    print(f"Logs and screenshots in {out}")
    (out / "results.json").write_text(json.dumps({"mode": "device-network", "model": model,
                                                  "timings": timings, "checks": checks}, indent=2))
    return 0 if passed == len(checks) else 1


def main():
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--out", type=Path, default=Path("e2e/out"))
    common.add_argument("--timeout", type=float, default=240, help="seconds to wait for page results")
    common.add_argument("--no-internet", action="store_true", help="skip the example.com direct check")
    common.add_argument("--signed-app", type=Path, default=Path(__file__).parent / "signed-app",
                        help="the signed test app's files (check 14)")
    common.add_argument("--open", dest="transport", action="store_const", const="dumbpipe",
                        default="paired",
                        help="put `dumbpipe listen-tcp` endpoints in front of the test app and add"
                             " their bare tickets, instead of pairing with `kith serve`")

    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="mode", required=True)

    desktop = sub.add_parser("desktop", parents=[common], help="desktop Firefox")
    desktop.add_argument("--extension", required=True, type=Path)
    desktop.add_argument("--firefox", required=True)
    desktop.add_argument("--headed", action="store_true", help="show the browser window")
    desktop.add_argument("--keep-open", action="store_true",
                         help="wait for Enter before closing (implies --headed)")
    desktop.add_argument("--pref", action="append", default=[], type=parse_pref,
                         metavar="NAME=VALUE",
                         help="extra Firefox pref, or one overriding the app's (value parsed as JSON if possible)")

    device = sub.add_parser("device", parents=[common], help="Android app on a USB device or the emulator")
    device.add_argument("--serial", help="adb serial, if several devices are connected")
    device.add_argument("--install", type=Path, metavar="APK", help="install this APK first")
    device.add_argument("--ui", action="store_true",
                        help="drive the app's own screens instead: add, open, restart, remove")
    device.add_argument("--network", action="store_true",
                        help="connection status under network trouble: servers killed, airplane mode,"
                             " Wi-Fi off, not paired (changes the device's network; restored after)")

    args = ap.parse_args()
    if getattr(args, "network", False):
        out = (args.out / "device-network").resolve()
        out.mkdir(parents=True, exist_ok=True)
        return run_network(args, out)
    if getattr(args, "ui", False):
        out = (args.out / "device-ui").resolve()
        out.mkdir(parents=True, exist_ok=True)
        return run_ui(args, out)
    suffix = "-open" if args.transport == "dumbpipe" else ""
    out = (args.out / (args.mode + suffix)).resolve()
    out.mkdir(parents=True, exist_ok=True)
    return run_desktop(args, out) if args.mode == "desktop" else run_device(args, out)


if __name__ == "__main__":
    sys.exit(main())
