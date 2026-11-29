"""Connection status under network trouble (check.py device --network),
with two apps that poll their server every 500 ms (`/poll`): app
(minimal-ui: the bar) and other (standalone). In turn: other's server
killed (the pill, the sheet, a reload failing fast to the offline screen
with last seen, the list's statuses), restarted (the window recovers by
itself), airplane mode on and off, Wi-Fi off with mobile data on and back
(the stall a path change causes), Kith restarted (the first connection
direct, from remembered addresses), a server killed and restarted under a
page that records what `window.kith` tells it, and the phone removed from
app's server (not paired, without a dial per load). Both apps poll the
test app, whose arrival times show stalls.

A mode of its own rather than tests in test_ui.py: it changes the device's
network (Wi-Fi, data and airplane mode are restored at the end, also on
failure) and spends most of its time waiting on timeouts. Timings go to
info.json.
"""

import json
import re
import shlex
import subprocess
import time
from types import SimpleNamespace

import pytest

from kith_e2e import (HOME_ACTIVITY, PACKAGE, PROBLEM_DELAY, Backend, Ui, default_network, failed,
                      paired_clients, plain_text, restore_network, short_id, testapp)

OUT = "device-network"


def make_flow(out, dev, ui, backend, step, timings):
    """The network checks' sections and what they share, as closures
    over the device, the servers and the apps' hosts."""
    app_host, other_host = backend.host_list
    app_link, other_link = backend.link_list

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
            # The newest: the longest log (reports sent at once can
            # arrive out of order).
            got = [r for r in testapp(backend, "/reports/kith") if r.get("host") == host]
            newest = max(got, key=lambda r: len(r["log"]), default=None)
            if newest and done(newest["log"]):
                return newest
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

    def ensure_added():
        """Both apps on the list, as connected_checks leaves them, when it
        didn't run."""
        saved = {a["host"] for a in json.loads(dev.adb("shell", "run-as", PACKAGE, "cat", "no_backup/apps.json",
                                                         check=False) or '{"apps": []}')["apps"]}
        for link, host in ((other_link, other_host), (app_link, app_host)):
            if host not in saved:
                add(link, host)

    def connected_checks():
        """Both apps added, each polling in its own window; the list says
        connected, and its menu's Connection opens the sheet."""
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

    def killed_checks():
        """1, 2. Other's server killed while it polls (standalone, no bar): the
        pill, the sheet, a reload failing fast to the offline screen, the
        list; then the server back with the same state: the window reloads
        by itself."""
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

    def airplane_checks():
        """3. Airplane mode, with app (minimal-ui: the bar) polling."""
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

    def wifi_checks():
        """4. Wi-Fi off, mobile data on: a new path; then Wi-Fi again."""
        open_from_list(app_host)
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

    def restart_checks():
        """5. Kith restarted: the first connection is direct at once."""
        # 5. Kith restarted: the first connection is direct at once.
        restore_network(dev)
        dev.adb("shell", "am", "force-stop", PACKAGE)
        addrs = dev.adb("shell", "run-as", PACKAGE, "cat", "no_backup/direct-addrs", check=False)
        saved = json.loads(dev.adb("shell", "run-as", PACKAGE, "cat", "no_backup/apps.json"))["apps"]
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

    def kith_api_checks():
        """6. What the page sees (window.kith, web/kith.d.ts)."""
        open_from_list(app_host)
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
        # docs/web-apps.md, "Phone or desktop".
        # Not (pointer: coarse): Gecko says fine for a touch screen that
        # takes a stylus too, as the emulator's does.
        step("media queries: no (hover: hover)", first.get("hover") is False, json.dumps(first))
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

    def not_paired_checks():
        """7. Not paired: app's server removes this phone."""
        open_from_list(app_host)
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

    return SimpleNamespace(**locals())


@pytest.fixture(scope="module")
def flow(out, dev, info):
    ui = Ui(dev)
    dev.adb("shell", "pm", "clear", PACKAGE)
    dev.adb("shell", "input", "keyevent", "KEYCODE_WAKEUP")
    dev.adb("shell", "wm", "dismiss-keyguard", check=False)
    dev.adb("shell", "svc", "power", "stayon", "usb", check=False)
    network = restore_network(dev)
    if network != "WIFI":
        pytest.exit(f"default network is {network}, not Wi-Fi", returncode=2)
    current = SimpleNamespace(step=None)
    timings = info.setdefault("timings", {})
    with Backend(out) as backend:
        f = make_flow(out, dev, ui, backend, lambda *a: current.step(*a), timings)
        f.current = current
        for host in (f.app_host, f.other_host):
            testapp(backend, "/landing", {host: "/poll"})
        testapp(backend, "/manifest", {f.other_host: {"display": "standalone", "name": "Kith Other",
                                                      "theme_color": "#0d47a1",
                                                      "background_color": "#e3f2fd"}})
        print(f"device: {dev.model}; network check")
        try:
            yield f
        finally:
            network = restore_network(dev)
            dev.adb("shell", "svc", "power", "stayon", "false", check=False)
            print(f"network restored: default {network}; timings {json.dumps(timings)}")


@pytest.fixture(autouse=True)
def section(request, flow, step, out):
    flow.current.step = step
    yield
    if failed(request):
        name = request.node.name.removeprefix("test_")
        flow.ui.screenshot(out / f"failure-{name}.png")
        flow.dev.save_log(f"failure-{name}")
        flow.backend.restart_stopped()
        restore_network(flow.dev)


@pytest.fixture
def added(flow):
    flow.ensure_added()


def test_connected(flow):
    flow.connected_checks()


def test_server_killed(flow, added):
    flow.killed_checks()


def test_airplane_mode(flow, added):
    flow.airplane_checks()


def test_wifi_change(flow, added):
    flow.wifi_checks()


def test_kith_restarted(flow, added):
    flow.restart_checks()


def test_window_kith(flow, added):
    flow.kith_api_checks()


def test_not_paired(flow, added):
    flow.not_paired_checks()
