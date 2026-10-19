"""Spike check runner.

Both modes start the test app and the SOCKS proxy on this machine, load the
check page in a Gecko browser that routes *.alt through the proxy, and
collect the page's results. Check 9 (non-.alt traffic bypasses the proxy) is
done here by navigation.

By default the proxy maps myapp.alt and otherapp.alt straight to the test
app over TCP. With --iroh, two `dumbpipe listen-tcp` endpoints (one per
origin) front the test app and the proxy reaches them over iroh, so the hosts
become <endpoint id>.alt. With --paired, two `tunnel serve` endpoints do the
same in Kith's paired mode: each makes an invite and the proxy pairs with it
through the kith://add link. (Phase 2)

With --in-app (device only, with --iroh or --paired), there is no proxy on
this machine: the app runs the proxy and iroh itself and gets the tickets or
kith://add links as the `add` intent extra. Hosts come from the servers
(dumbpipe tickets decoded here, `tunnel serve`'s JSON line) and are checked
against what the app reports; tunnel counts and connect times come from
logcat. Only the test app's port is reversed, for check 9. (Phase 3)

  desktop  Firefox via geckodriver; the extension is loaded as a temporary
           add-on with the proxy config baked into config.js. (Phase 1A)
  device   The installed Android app (GeckoView) on a USB-connected phone,
           reaching the proxy through `adb reverse`. The app passes the proxy
           config to the built-in extension over native messaging, and the
           extension sets prefs through its experiment API. (Phase 1B)

Run through the flake so every tool is pinned:

    nix run .#desktop-check -- [--iroh | --paired] [--headed] [--pref name=value ...]
    nix run .#device-check  -- [--iroh | --paired] [--in-app] [--serial SERIAL] [--keep-submit-warning]
    nix run .#device-check  -- --ui

With --ui, the runner drives the app's own UI instead of the page-check
browser: two `tunnel serve` servers, apps added through the paste field and
a kith://add VIEW intent, the page checks in the app window, a restart that
must reopen the saved app without a new invite, every web dialog answered
through the native dialogs (/dialogs on the test app; a file upload through
the debug build's file prompt hook), site data persisting and cleared by
removal (/storage), the offline screen with the server stopped and its
auto-retry once it is back, the not-paired screen after `tunnel serve
remove` and pairing again from it, and removal. Screenshots go to the out
dir. (Phase 3)
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shlex
import shutil
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

DIRECT_HOSTS = ("myapp.alt", "otherapp.alt")
PACKAGE = "dev.irohdirect.browser"
# Debug builds only: the page checks' browser, configured by intent extras.
ACTIVITY = f"{PACKAGE}/.TestBrowserActivity"
# The launcher: the app list.
HOME_ACTIVITY = f"{PACKAGE}/.HomeActivity"
LOG_TAG = "IrohBrowser"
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
    """The test app plus the SOCKS proxy in front of it, and with iroh the
    server endpoints in between.

    transport: "direct" (TCP), "dumbpipe" or "paired".
    in_app: no proxy here; `links` are for the app to add (iroh only).
    """

    def __init__(self, out, transport="direct", in_app=False):
        self.out = out
        self.transport = transport
        self.in_app = in_app
        self.procs = []
        # `tunnel serve` processes by name, so the UI check can stop and
        # restart them.
        self.servers = {}
        self.proxy = None
        self.socks_log = None

    def __enter__(self):
        self.app_port = free_port()
        self.app_log = self.out / "testapp.log"
        self.procs.append(subprocess.Popen(
            ["testapp", "--listen", f"127.0.0.1:{self.app_port}"],
            stderr=open(self.app_log, "w")))
        wait_for_port(self.app_port)

        via = {"direct": "direct TCP", "dumbpipe": "via iroh (dumbpipe)",
               "paired": "via iroh (Kith paired mode)"}[self.transport]
        if self.transport == "dumbpipe":
            tickets = [self.start_dumbpipe(name) for name in ("app", "other")]
            links = [(t, host_from_ticket(t)) for t in tickets]
            targets = [a for t in tickets for a in ("--dumbpipe", t)]
        elif self.transport == "paired":
            links = [self.start_kith_server(name) for name in ("app", "other")]
            # A fresh phone identity, so pairing really happens every run.
            identity = self.out / "identity"
            identity.unlink(missing_ok=True)
            targets = ["--identity", str(identity)]
            targets += [a for link, _ in links for a in ("--add", link)]
        else:
            targets = [a for host in DIRECT_HOSTS
                       for a in ("--map", f"{host}=127.0.0.1:{self.app_port}")]

        if self.in_app:
            # The phone pairs itself, from the identity it keeps.
            self.link_list = [link for link, _ in links]
            self.links = " ".join(self.link_list)
            hosts = [host for _, host in links]
            print(f"test app on 127.0.0.1:{self.app_port}, no proxy here (in-app), {via}")
        else:
            self.socks_log = self.out / "socks.log"
            socks = subprocess.Popen(
                ["tunnel", "socks", *targets],
                env={**os.environ, "RUST_LOG": "info,tunnel_core=debug"},
                stdout=subprocess.PIPE, stderr=open(self.socks_log, "w"), text=True)
            self.procs.append(socks)
            self.proxy = json.loads(socks.stdout.readline())
            hosts = self.proxy["hosts"]
            print(f"test app on 127.0.0.1:{self.app_port}, SOCKS5 on 127.0.0.1:{self.proxy['port']}, {via}")
        self.app_host, self.other_host = hosts
        self.host_list = hosts
        self.hosts = ",".join(hosts)
        self.page_url = f"http://{self.app_host}/?other={self.other_host}"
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

    def start_kith_server(self, name, timeout=30):
        """Starts `tunnel serve` in front of the test app with a fresh state
        directory, and returns a kith://add link with a one-time invite and
        the server's host."""
        state = self.out / f"serve-{name}"
        shutil.rmtree(state, ignore_errors=True)
        host = self.run_kith_server(name)
        # The server writes its address (relay + direct addresses) once it
        # knows it; invites made before that only carry the id.
        deadline = time.time() + timeout
        while not (state / "addr").exists():
            if time.time() > deadline:
                raise RuntimeError(f"tunnel serve wrote no address (see {self.out / f'serve-{name}.log'})")
            time.sleep(0.2)
        return self.invite(name), host

    def run_kith_server(self, name):
        """Starts `tunnel serve` on the state directory of `name` (as it
        is: a restart keeps its key and allowed phones) and returns its
        host. The log is appended to."""
        state = self.out / f"serve-{name}"
        log = self.out / f"serve-{name}.log"
        server = subprocess.Popen(
            ["tunnel", "serve", "--upstream", f"127.0.0.1:{self.app_port}", "--state", str(state)],
            env={**os.environ, "RUST_LOG": "info,kith_server=debug"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=open(log, "a"), text=True)
        self.procs.append(server)
        self.servers[name] = server
        return json.loads(server.stdout.readline())["host"]

    def stop_kith_server(self, name):
        """Stops `tunnel serve` for `name` (SIGTERM: it closes its
        connections and exits)."""
        server = self.servers.pop(name)
        server.terminate()
        server.wait(timeout=15)

    def invite(self, name):
        """A new one-time kith://add link for server `name`."""
        invite = subprocess.run(
            ["tunnel", "serve", "invite", "--state", str(self.out / f"serve-{name}"), "--label", "check.py"],
            check=True, capture_output=True, text=True)
        return invite.stdout.strip()

    def socks_text(self):
        """The Mac-side proxy's log."""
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
    xpi = out_dir / "iroh-tunnel.xpi"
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

    with Backend(out, transport=args.transport) as backend:
        xpi = build_xpi(args.extension, backend.proxy, out)

        opts = Options()
        opts.binary_location = args.firefox
        if not (args.headed or args.keep_open):
            opts.add_argument("-headless")
        # Harness-only: show raw JSON so check 9 can read /whoami.
        prefs = {"devtools.jsonview.enabled": False}
        if not args.no_allowlist:
            prefs["dom.securecontext.allowlist"] = backend.hosts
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

    with Backend(out, transport=args.transport, in_app=args.in_app) as backend:
        ports = [backend.app_port] + ([] if args.in_app else [backend.proxy["port"]])
        for port in ports:
            dev.adb("reverse", f"tcp:{port}", f"tcp:{port}")
        if args.in_app:
            # Every launch is a new process, so the app adds the links each
            # time; after the first, pairing finds the phone already allowed.
            proxy_extras = {"add": backend.links}
        else:
            proxy_extras = {
                "socks_port": backend.proxy["port"],
                "socks_user": backend.proxy["username"],
                "socks_pass": backend.proxy["password"],
                "hosts": backend.hosts,
            }
        checks, prompts, stats, info = [], [], {"times": []}, {}
        try:
            # Main run: the page checks.
            print(f"device: {model}; running page checks…")
            dev.launch(url=backend.page_url, keep_submit_warning=args.keep_submit_warning,
                       **proxy_extras)
            if args.in_app:
                ready = wait_for_tunnel(dev, backend, checks)
                if ready:
                    info["tunnel_ready"] = ready
                    print(f"in-app tunnel ready: {ready}")
            msg = wait_for_config(dev, backend.host_list, 60)
            configured = msg is not None
            log = dev.log()
            if m := re.search(r"EXTENSION_INSTALL_FAILED.*", log):
                checks.append(check("1B extension installed", False, m.group(0)))
            if configured:
                applied = msg.get("prefs", {})
                allowlist = applied.get("dom.securecontext.allowlist") or ""
                # Order doesn't matter; the in-app tunnel sends all its hosts.
                ok = msg.get("ok") and set(allowlist.split(",")) == set(backend.host_list)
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
            stats = tunnel_stats(main_log if args.in_app else backend.socks_text())
            if page:
                print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
                checks += page["checks"]
            else:
                checks.append(check("page checks", False, "page never reported results"))

            # 9. Hosts outside *.alt go direct.
            whoami = f"http://127.0.0.1:{backend.app_port}/whoami"
            dev.launch(url=whoami, **proxy_extras)
            stop = dev.wait_for_log(r"PAGE_STOP url=\S*/whoami success=(\w+)", 60)
            seen = backend.app_saw(rf"GET /whoami host=127\.0\.0\.1:{backend.app_port}")
            checks.append(check("9 direct (loopback)", stop and stop.group(1) == "true" and seen,
                                "testapp saw Host: 127.0.0.1" if seen else "no direct request seen"))
            dev.save_log("direct-loopback")
            if args.in_app:
                # A new process: the master secret must have been read back,
                # or pairing again would have been refused.
                info["identity_persisted"] = "master secret loaded" in dev.log()

            if not args.no_internet:
                dev.launch(url="https://example.com/", **proxy_extras)
                title = dev.wait_for_log(r"TITLE (Example Domain)", 60)
                checks.append(check("9 direct (internet)", title,
                                    "title: Example Domain" if title else "page didn't load"))
                dev.save_log("direct-internet")

            # Fail closed: no config ever reaches the extension, so *.alt
            # loads must error rather than go direct. In-app, the tunnel
            # still runs, so this also shows the extension, not a missing
            # proxy, is what holds the request back.
            before = 0 if args.in_app else tunnels_opened(backend.socks_text())
            dev.launch(url=f"http://{backend.app_host}/?failclosed", skip_config=True,
                       **({"add": backend.links} if args.in_app else {}))
            failed = dev.wait_for_log(
                rf"(LOAD_ERROR uri=http://{re.escape(backend.app_host)}/\?failclosed.*"
                r"|PAGE_STOP url=\S*failclosed success=false)",
                60)
            detail = failed.group(1) if failed else "load didn't fail"
            ok = bool(failed)
            if args.in_app:
                running = dev.wait_for_log(r"TUNNEL_READY", 30)
                after = tunnels_opened(dev.log())
                if not running:
                    ok = False
                    detail += "; in-app tunnel never became ready"
            else:
                after = tunnels_opened(backend.socks_text())
            leaked = after != before or backend.app_saw(r"failclosed")
            if leaked:
                detail += "; but a request got through"
            checks.append(check("1B fail closed without config", ok and not leaked, detail))
            dev.save_log("fail-closed")
        finally:
            dev.adb("reverse", "--remove-all", check=False)

        return report(checks, prompts, out,
                      {"mode": "device", "transport": args.transport, "in_app": args.in_app,
                       "model": model, "keep_submit_warning": args.keep_submit_warning, **info},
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
    line, or None after adding a failed check (only on failure, so a pass
    has the same checks as the other modes)."""
    m = dev.wait_for_log(r"(TUNNEL_READY port=(\d+) hosts=\[(.*)\]|TUNNEL_ADD_FAILED.*)", timeout)
    if not m or not m.group(1).startswith("TUNNEL_READY"):
        checks.append(check("3 in-app tunnel ready", False,
                            m.group(1) if m else f"no TUNNEL_READY within {timeout} s"))
        return None
    hosts = m.group(3).split(",")
    if hosts != backend.host_list:
        checks.append(check("3 in-app tunnel ready", False,
                            f"app reports hosts {hosts}, servers say {backend.host_list}"))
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
        x1, y1, x2, y2 = map(int, re.findall(r"\d+", node["bounds"]))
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

    def tap_center(self):
        """The middle of the screen: the test pages put the control to tap
        there, filling the window (web content isn't in the UI dump)."""
        w, h = map(int, re.search(r"(\d+)x(\d+)", self.dev.adb("shell", "wm", "size")).groups())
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

    def screenshot(self, path):
        data = subprocess.run(self.dev.prefix + ["exec-out", "screencap", "-p"],
                              check=True, capture_output=True).stdout
        path.write_bytes(data)
        print(f"  screenshot {path}")


def without_invite(link):
    """A kith://add link minus its one-time invite."""
    return re.sub(r"&invite=[^&]*", "", link)


def short_fingerprint(host):
    return f"{host[:4]}-{host[4:8]}"


def paired_clients(state):
    """Phone ids on a `tunnel serve` server's allowed list."""
    out = subprocess.run(["tunnel", "serve", "clients", "--state", str(state)],
                         check=True, capture_output=True, text=True).stdout
    return [line.split()[0] for line in out.splitlines()[1:] if line.strip()]


def run_ui(args, out):
    """The app list end to end: add one app by pasting its kith://add link
    and one through a VIEW intent (as when the system camera scans its QR
    code), run the page checks in the app window, restart the app and open
    the saved app without a new invite, then remove both."""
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
        """For the screenshot: wait for the countdown between attempts."""
        try:
            ui.wait(text="Trying again", timeout=20)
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
            subprocess.run(["tunnel", "serve", "remove", "--state", str(state), phone],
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

    with Backend(out, transport="paired", in_app=True) as backend:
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
        print(f"device: {model}; UI check")
        try:
            # 1. Empty list.
            home(clear_log=True, stop=True)
            ui.wait(rid="empty_state")
            ui.screenshot(out / "list-empty.png")
            step("empty state", True)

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

            # 6. Web dialogs, answered through the native UI.
            dialog_checks(app_host)

            # 7. Site data: it persists, and removing the app clears it.
            storage_checks(other_host, other_link)

            # 8. Offline: the server stops, then comes back.
            offline_checks(app_host)

            # 9. Not paired: the server removed this phone; pair again from
            # the screen's action.
            not_paired_checks(app_host)

            # 10. Remove both (menu and long-press).
            home(clear_log=True)
            ui.tap(rid=f"menu:{app_host}")
            ui.tap(rid="remove")
            ui.tap(rid="confirm_remove")
            ui.wait(rid=f"app:{app_host}", gone=True)
            ui.tap(rid=f"app:{other_host}", long=True, fx=0.2)
            ui.tap(rid="remove")
            ui.tap(rid="confirm_remove")
            ui.wait(rid="empty_state")
            deadline = time.time() + 10
            while dev.log().count("APP_REMOVED") < 2 and time.time() < deadline:
                time.sleep(0.3)
            step("both removed, list empty", dev.log().count("APP_REMOVED") == 2)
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


def main():
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument("--out", type=Path, default=Path("spike/out"))
    common.add_argument("--timeout", type=float, default=240, help="seconds to wait for page results")
    common.add_argument("--no-internet", action="store_true", help="skip the example.com direct check")
    transport = common.add_mutually_exclusive_group()
    transport.add_argument("--iroh", dest="transport", action="store_const", const="dumbpipe",
                           help="put dumbpipe endpoints between the proxy and the test app (Phase 2)")
    transport.add_argument("--paired", dest="transport", action="store_const", const="paired",
                           help="put `tunnel serve` endpoints in front and pair with them (Phase 2)")
    common.set_defaults(transport="direct")

    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="mode", required=True)

    desktop = sub.add_parser("desktop", parents=[common], help="desktop Firefox (Phase 1A)")
    desktop.add_argument("--extension", required=True, type=Path)
    desktop.add_argument("--firefox", required=True)
    desktop.add_argument("--headed", action="store_true", help="show the browser window")
    desktop.add_argument("--keep-open", action="store_true",
                         help="wait for Enter before closing (implies --headed)")
    desktop.add_argument("--no-allowlist", action="store_true",
                         help="don't set dom.securecontext.allowlist (negative control)")
    desktop.add_argument("--pref", action="append", default=[], type=parse_pref,
                         metavar="NAME=VALUE", help="extra Firefox pref (value parsed as JSON if possible)")

    device = sub.add_parser("device", parents=[common], help="Android app on a USB device (Phase 1B)")
    device.add_argument("--serial", help="adb serial, if several devices are connected")
    device.add_argument("--install", type=Path, metavar="APK", help="install this APK first")
    device.add_argument("--keep-submit-warning", action="store_true",
                        help="leave security.warn_submit_secure_to_insecure at its default")
    device.add_argument("--in-app", action="store_true",
                        help="the app runs the proxy and iroh itself; needs --iroh or --paired (Phase 3)")
    device.add_argument("--ui", action="store_true",
                        help="drive the app list instead: add, open, restart, remove (Phase 3)")

    args = ap.parse_args()
    if getattr(args, "ui", False):
        out = (args.out / "device-ui").resolve()
        out.mkdir(parents=True, exist_ok=True)
        return run_ui(args, out)
    in_app = getattr(args, "in_app", False)
    if in_app and args.transport == "direct":
        ap.error("--in-app needs --iroh or --paired (the in-app proxy only speaks iroh)")
    suffix = {"direct": "", "dumbpipe": "-iroh", "paired": "-paired"}[args.transport]
    suffix += "-in-app" if in_app else ""
    out = (args.out / (args.mode + suffix)).resolve()
    out.mkdir(parents=True, exist_ok=True)
    return run_desktop(args, out) if args.mode == "desktop" else run_device(args, out)


if __name__ == "__main__":
    sys.exit(main())
