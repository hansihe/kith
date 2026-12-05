"""What the end-to-end checks share: the test app and the servers in front
of it (Backend), the device over adb (Device) and its screens (Ui), and
helpers. The checks themselves are the test_*.py modules beside it; see
check.py and docs/testing.md."""

import base64
import functools
import http.server
import json
import os
import re
import shlex
import shutil
import socket
import struct
import subprocess
import threading
import time
import urllib.error
import urllib.request
import xml.etree.ElementTree as ET
import zipfile
from collections import Counter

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


# What `kith serve` exposes the test app as, besides serving it (check 15).
EXPOSED_LABEL = "dev"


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
        # Every host the browser may reach: check 10c's targets.
        self.all_hosts = expected
        self.hosts = ",".join(self.all_hosts)
        # Apps are https origins, TLS ended by the tunnel.
        self.page_url = f"https://{self.app_host}/?other={self.other_host}&backend={self.backend_host}"
        if self.transport == "paired":
            # Check 15: dumbpipe servers expose nothing.
            self.page_url += f"&exposed={EXPOSED_LABEL}"
        if self.signed_app:
            self.signed_page_url = (f"https://{self.signed_host}/?backend={self.signed_backend_host}"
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
            ["kith", "serve", "--upstream", f"127.0.0.1:{self.app_port}", "--state", str(state),
             # Check 15: the test app again, as what the server exposes.
             "--expose", f"{EXPOSED_LABEL}=127.0.0.1:{self.app_port}"],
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

    def restart_stopped(self):
        """Starts again any `kith serve` stopped or killed (after a section
        that failed before it did so itself)."""
        for name in ("app", "other"):
            if name not in self.servers and (self.out / f"serve-{name}").exists():
                self.run_kith_server(name)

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


def report_stats(stats, info):
    """Prints and notes the tunnels' connect times and paths (see
    tunnel_stats)."""
    times = stats["times"]
    if not times:
        return
    paths = {p: stats["paths"].count(p) for p in sorted(set(stats["paths"]))}
    info.update(iroh_connect_ms=times, iroh_paths=paths)
    ordered = sorted(times)
    print(f"\n{len(times)} tunnels over iroh; the first took {times[0]} ms;"
          f" median {ordered[len(times) // 2]} ms, max {ordered[-1]} ms; paths: {paths}")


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


def failed(request):
    """Whether the running test failed, in a fixture's teardown (see
    conftest's pytest_runtest_makereport)."""
    rep = getattr(request.node, "rep_call", None)
    return rep is None or rep.failed


# --- device -----------------------------------------------------------------


class Device:
    def __init__(self, serial, out):
        self.serial = serial
        self.prefix = ["adb"] + (["-s", serial] if serial else [])
        self.out = out

    def adb(self, *args, check=True, timeout=120):
        """An adb command's output. One that hangs (adb sometimes does, after
        a process is killed) fails the test after `timeout` seconds rather
        than stalling the run."""
        return subprocess.run(self.prefix + list(args), check=check, timeout=timeout,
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


def wait_for_config(dev, timeout):
    """The extension's confirmation of a config it applied (the tunnel's
    proxy, its CA trusted). On timeout it returns the last one seen (a
    failed one), or None."""
    deadline = time.time() + timeout
    last = None
    while True:
        for m in re.finditer(r"CONFIGURED (\{.*\})", dev.log()):
            last = json.loads(m.group(1))
            if last.get("ok"):
                return last
        if time.time() > deadline:
            return last
        time.sleep(0.5)


def wait_for_tunnel(dev, backend, timeout=90):
    """Waits for the in-app tunnel to add every link. Returns the marker
    line, or raises with what went wrong."""
    m = dev.wait_for_log(r"(TUNNEL_READY port=(\d+) hosts=\[(.*)\]|TUNNEL_ADD_FAILED.*)", timeout)
    if not m or not m.group(1).startswith("TUNNEL_READY"):
        raise RuntimeError(m.group(1) if m else f"no TUNNEL_READY within {timeout} s")
    hosts = m.group(3).split(",")
    if hosts != backend.page_hosts:
        raise RuntimeError(f"app reports hosts {hosts}, expected {backend.page_hosts}")
    return m.group(1)


# --- device UI (app list) -----------------------------------------------------


class Ui:
    """Drives the app's native UI: looks at the screen through uiautomator2
    (its server, pushed to the device on first use, answers a dump in tens
    of milliseconds, where `uiautomator dump` waits for the screen to go
    idle: seconds while a web page is showing), and taps and types with
    `adb shell input`. The Compose screens expose their test tags as
    resource ids."""

    def __init__(self, dev):
        self.dev = dev
        self._u2 = None

    @property
    def u2(self):
        if self._u2 is None:
            import uiautomator2  # only the UI and network modes need it
            self._u2 = uiautomator2.connect(self.dev.serial)
        return self._u2

    def dump(self):
        """The current window hierarchy as a list of node attribute dicts,
        or None if it can't be read just now."""
        try:
            xml = self.u2.dump_hierarchy()
            root = ET.fromstring(xml.encode())
        except Exception as e:  # the server restarting, a window changing
            print(f"  (dump failed: {e})")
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
        # Wait for the node to stay put (a sheet sliding in, a list
        # settling: dumps don't wait for animations) and to be enabled
        # (confirm buttons are disabled for a moment after their dialog
        # appears, rememberArmed: a tap then would be lost).
        key = node.get("resource-id") or None
        key_text = None if key else text
        deadline = time.time() + timeout if key or key_text else 0
        while time.time() < deadline:
            time.sleep(0.15)
            again = self.find(self.dump(), key, key_text)
            if again is None:
                break  # gone (or not findable again): tap where it was
            settled = again["bounds"] == node["bounds"]
            node = again
            if settled and node.get("enabled") != "false":
                break
        x1, y1, x2, y2 = bounds(node)
        x, y = x1 + int((x2 - x1) * fx), (y1 + y2) // 2
        if long:
            self.dev.adb("shell", "input", "swipe", str(x), str(y), str(x), str(y), "800")
        else:
            self.dev.adb("shell", "input", "tap", str(x), str(y))

    def set_text(self, rid, text):
        """Sets field `rid`'s text through accessibility (Compose's SetText),
        not the keyboard: long links typed with `input text` lose
        characters on a slow emulator. Waits until the field has it."""
        self.u2(resourceId=rid).set_text(text)
        got = self.wait_text(rid, text, timeout=10)
        if got != text:
            raise RuntimeError(f"UI: field {rid} has {got!r} after setting {text!r}")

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
                              check=True, timeout=60, capture_output=True).stdout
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
                              check=True, timeout=60, capture_output=True).stdout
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
