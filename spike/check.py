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
"""

import argparse
import base64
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
import zipfile
from pathlib import Path

DIRECT_HOSTS = ("myapp.alt", "otherapp.alt")
PACKAGE = "dev.irohdirect.browser"
ACTIVITY = f"{PACKAGE}/.MainActivity"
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
            self.links = " ".join(link for link, _ in links)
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
        log = self.out / f"serve-{name}.log"
        server = subprocess.Popen(
            ["tunnel", "serve", "--upstream", f"127.0.0.1:{self.app_port}", "--state", str(state)],
            env={**os.environ, "RUST_LOG": "info,kith_server=debug"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=open(log, "w"), text=True)
        self.procs.append(server)
        host = json.loads(server.stdout.readline())["host"]
        # The server writes its address (relay + direct addresses) once it
        # knows it; invites made before that only carry the id.
        deadline = time.time() + timeout
        while not (state / "addr").exists():
            if time.time() > deadline:
                raise RuntimeError(f"tunnel serve wrote no address (see {log})")
            time.sleep(0.2)
        invite = subprocess.run(
            ["tunnel", "serve", "invite", "--state", str(state), "--label", "check.py"],
            check=True, capture_output=True, text=True)
        return invite.stdout.strip(), host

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
            configured = dev.wait_for_log(r"CONFIGURED (\{.*\})", 60)
            log = dev.log()
            if m := re.search(r"EXTENSION_INSTALL_FAILED.*", log):
                checks.append(check("1B extension installed", False, m.group(0)))
            if configured:
                msg = json.loads(configured.group(1))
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

    args = ap.parse_args()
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
