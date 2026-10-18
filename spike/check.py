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

  desktop  Firefox via geckodriver; the extension is loaded as a temporary
           add-on with the proxy config baked into config.js. (Phase 1A)
  device   The installed Android app (GeckoView) on a USB-connected phone,
           reaching the proxy through `adb reverse`. The app passes the proxy
           config to the built-in extension over native messaging, and the
           extension sets prefs through its experiment API. (Phase 1B)

Run through the flake so every tool is pinned:

    nix run .#desktop-check -- [--iroh | --paired] [--headed] [--pref name=value ...]
    nix run .#device-check  -- [--iroh | --paired] [--serial SERIAL] [--keep-submit-warning]
"""

import argparse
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


# --- shared -----------------------------------------------------------------


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def plain_text(path):
    """A log file's text without ANSI colour codes."""
    return re.sub(r"\x1b\[[0-9;]*m", "", path.read_text())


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
    """

    def __init__(self, out, transport="direct"):
        self.out = out
        self.transport = transport
        self.procs = []

    def __enter__(self):
        self.app_port = free_port()
        self.app_log = self.out / "testapp.log"
        self.procs.append(subprocess.Popen(
            ["testapp", "--listen", f"127.0.0.1:{self.app_port}"],
            stderr=open(self.app_log, "w")))
        wait_for_port(self.app_port)

        if self.transport == "dumbpipe":
            targets = []
            for name in ("app", "other"):
                targets += ["--dumbpipe", self.start_dumbpipe(name)]
        elif self.transport == "paired":
            # A fresh phone identity, so pairing really happens every run.
            identity = self.out / "identity"
            identity.unlink(missing_ok=True)
            targets = ["--identity", str(identity)]
            for name in ("app", "other"):
                targets += ["--add", self.start_kith_server(name)]
        else:
            targets = [a for host in DIRECT_HOSTS
                       for a in ("--map", f"{host}=127.0.0.1:{self.app_port}")]

        self.socks_log = self.out / "socks.log"
        socks = subprocess.Popen(
            ["tunnel", "socks", *targets],
            env={**os.environ, "RUST_LOG": "info,tunnel_core=debug"},
            stdout=subprocess.PIPE, stderr=open(self.socks_log, "w"), text=True)
        self.procs.append(socks)
        self.proxy = json.loads(socks.stdout.readline())
        self.app_host, self.other_host = self.proxy["hosts"]
        self.hosts = ",".join(self.proxy["hosts"])
        self.page_url = f"http://{self.app_host}/?other={self.other_host}"
        via = {"direct": "direct TCP", "dumbpipe": "via iroh (dumbpipe)",
               "paired": "via iroh (Kith paired mode)"}[self.transport]
        print(f"test app on 127.0.0.1:{self.app_port}, SOCKS5 on 127.0.0.1:{self.proxy['port']}, {via}")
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
        directory, and returns a kith://add link with a one-time invite."""
        state = self.out / f"serve-{name}"
        shutil.rmtree(state, ignore_errors=True)
        log = self.out / f"serve-{name}.log"
        server = subprocess.Popen(
            ["tunnel", "serve", "--upstream", f"127.0.0.1:{self.app_port}", "--state", str(state)],
            env={**os.environ, "RUST_LOG": "info,kith_server=debug"},
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=open(log, "w"), text=True)
        self.procs.append(server)
        json.loads(server.stdout.readline())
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
        return invite.stdout.strip()

    def tunnels_opened(self):
        return self.socks_log.read_text().count("tunnel open")

    def connect_times(self):
        """Milliseconds to open each tunnel over iroh: for dumbpipe a new
        connection, for paired mode a stream (plus the connection, if none
        was open yet)."""
        return [int(ms) for ms in re.findall(r"connect_ms=(\d+)", plain_text(self.socks_log))]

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


def report(checks, prompts, out, extra, backend):
    width = max(len(c["name"]) for c in checks)
    for c in checks:
        print(f"  {'PASS' if c['ok'] else 'FAIL'}  {c['name']:<{width}}  {c['detail']}")
    for text in prompts:
        print(f"  PROMPT (dismissed): {text}")
    if times := sorted(backend.connect_times()):
        extra = {**extra, "iroh_connect_ms": times}
        print(f"\n{len(times)} tunnels over iroh; opening took median {times[len(times) // 2]} ms,"
              f" max {times[-1]} ms")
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
                          {"mode": "desktop", "transport": args.transport, "prefs": prefs}, backend)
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
        return self.adb("logcat", "-d", "-v", "brief", f"{LOG_TAG}:V", "GeckoConsole:V", "*:S")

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
    dev.adb("shell", "pm", "clear", PACKAGE)

    with Backend(out, transport=args.transport) as backend:
        for port in (backend.app_port, backend.proxy["port"]):
            dev.adb("reverse", f"tcp:{port}", f"tcp:{port}")
        proxy_extras = {
            "socks_port": backend.proxy["port"],
            "socks_user": backend.proxy["username"],
            "socks_pass": backend.proxy["password"],
            "hosts": backend.hosts,
        }
        checks, prompts = [], []
        try:
            # Main run: the page checks.
            print(f"device: {model}; running page checks…")
            dev.launch(url=backend.page_url, keep_submit_warning=args.keep_submit_warning,
                       **proxy_extras)
            configured = dev.wait_for_log(r"CONFIGURED (\{.*\})", 60)
            log = dev.log()
            if m := re.search(r"EXTENSION_INSTALL_FAILED.*", log):
                checks.append(check("1B extension installed", False, m.group(0)))
            if configured:
                msg = json.loads(configured.group(1))
                applied = msg.get("prefs", {})
                ok = msg.get("ok") and applied.get("dom.securecontext.allowlist") == backend.hosts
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
            prompts += prompts_in(dev.log())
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

            if not args.no_internet:
                dev.launch(url="https://example.com/", **proxy_extras)
                title = dev.wait_for_log(r"TITLE (Example Domain)", 60)
                checks.append(check("9 direct (internet)", title,
                                    "title: Example Domain" if title else "page didn't load"))
                dev.save_log("direct-internet")

            # Fail closed: no config ever reaches the extension, so *.alt
            # loads must error rather than go direct.
            before = backend.tunnels_opened()
            dev.launch(url=f"http://{backend.app_host}/?failclosed", skip_config=True)
            failed = dev.wait_for_log(
                rf"(LOAD_ERROR uri=http://{re.escape(backend.app_host)}/\?failclosed.*"
                r"|PAGE_STOP url=\S*failclosed success=false)",
                60)
            leaked = backend.tunnels_opened() != before or backend.app_saw(r"failclosed")
            checks.append(check("1B fail closed without config", failed and not leaked,
                                (failed.group(1) if failed else "load didn't fail")
                                + ("; but a request got through" if leaked else "")))
            dev.save_log("fail-closed")
        finally:
            dev.adb("reverse", "--remove-all", check=False)

        return report(checks, prompts, out,
                      {"mode": "device", "transport": args.transport, "model": model,
                       "keep_submit_warning": args.keep_submit_warning}, backend)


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

    args = ap.parse_args()
    suffix = {"direct": "", "dumbpipe": "-iroh", "paired": "-paired"}[args.transport]
    out = (args.out / (args.mode + suffix)).resolve()
    out.mkdir(parents=True, exist_ok=True)
    return run_desktop(args, out) if args.mode == "desktop" else run_device(args, out)


if __name__ == "__main__":
    sys.exit(main())
