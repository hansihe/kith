"""The browser checks in the installed app (check.py device), on a phone
or the emulator. The app runs the proxy and iroh itself and gets the links
as the `add` intent extra of its debug-only test browser; it passes the
proxy config to the built-in extension over native messaging, and the
extension sets prefs through its experiment API. Hosts come from the
servers (dumbpipe tickets decoded here, `kith serve`'s JSON line) and are
checked against what the app reports; tunnel counts and connect times come
from logcat. Only the test app's port is reversed, for check 9."""

import json
import re
import time

import pytest

from kith_e2e import (PACKAGE, Backend, prompts_in, report_stats, tunnel_stats, tunnels_opened,
                      wait_for_config, wait_for_tunnel)

OUT = "device"


@pytest.fixture(scope="module")
def backend(args, out, dev, info):
    # Prefs set through the experiment API persist in the GeckoView
    # profile. Start from a clean profile so a pass proves they were applied
    # at runtime. This also deletes the in-app tunnel's master secret, so
    # the phone pairs with a fresh identity.
    dev.adb("shell", "pm", "clear", PACKAGE)
    info.update(transport=args.transport, model=dev.model)
    with Backend(out, transport=args.transport, signed_app=args.signed_app) as backend:
        dev.adb("reverse", f"tcp:{backend.app_port}", f"tcp:{backend.app_port}")
        # The signed app's source, at the same address on the phone.
        dev.adb("reverse", f"tcp:{backend.signed_port}", f"tcp:{backend.signed_port}")
        try:
            yield backend
        finally:
            dev.adb("reverse", "--remove-all", check=False)


def launch_for(dev, backend, url, timeout=90):
    """Launches the test browser on `url` (a new process, which adds the
    links again: pairing then finds the phone allowed) and returns the
    page's results, or None."""
    dev.launch(url=url, add=backend.page_links, backend=backend.backend_extra)
    deadline = time.time() + timeout
    while time.time() < deadline:
        latest = backend.latest_results()
        if latest and latest["url"] == url:
            return latest
        time.sleep(1)
    return None


def page_steps(step, page, name):
    if not page:
        step(name, False, "page never reported results")
        return
    for c in page["checks"]:
        step(c["name"], c["ok"], c.get("detail", ""))


def test_page_checks(args, dev, backend, step, info):
    print(f"device: {dev.model}; running page checks…")
    dev.launch(url=backend.page_url, add=backend.page_links, backend=backend.backend_extra)
    try:
        info["tunnel_ready"] = wait_for_tunnel(dev, backend)
        step("3 in-app tunnel ready", True, info["tunnel_ready"])
    except RuntimeError as e:
        step("3 in-app tunnel ready", False, str(e))
    msg = wait_for_config(dev, 60)
    if m := re.search(r"EXTENSION_INSTALL_FAILED.*", dev.log()):
        step("1B extension installed", False, m.group(0))
    if msg is None:
        step("1B prefs via experiment API", False, "extension never confirmed config (see logcat-main.txt)")
        dev.save_log("main")
        return
    applied = msg.get("prefs", {})
    step("1B prefs via experiment API",
         msg.get("ok") and applied.get("network.http.max-persistent-connections-per-server") == 32,
         json.dumps(applied) if msg.get("ok") else msg.get("error"))
    ca = msg.get("ca") or {}
    step("1B local CA trusted via experiment API", msg.get("ok") and ca.get("trusted") is True,
         json.dumps(ca) if msg.get("ok") else msg.get("error"))

    deadline = time.time() + args.timeout
    page = None
    while time.time() < deadline and not page:
        page = backend.latest_results()
        time.sleep(1)
    dev.save_log("main")
    log = dev.log()
    info["prompts"] = prompts_in(log)
    report_stats(tunnel_stats(log), info)
    if page:
        print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
    page_steps(step, page, "page checks")


def test_signed_app(dev, backend, step):
    """14. A signed app, served by the in-app tunnel from verified files
    (installed by the first launch, loaded from storage then). It reports
    through its backend."""
    page = launch_for(dev, backend, backend.signed_page_url)
    dev.save_log("signed-app")
    page_steps(step, page, "14 signed app")


def test_cross_app_page(dev, backend, step):
    """10c. A page outside .alt can't reach the apps."""
    page = launch_for(dev, backend, backend.xapp_page_url)
    dev.save_log("xapp-page")
    page_steps(step, page, "10c from a non-.alt page: blocked")


def test_direct_loopback(dev, backend, step, info):
    """9. Hosts outside *.alt go direct."""
    dev.launch(url=f"http://127.0.0.1:{backend.app_port}/whoami", add=backend.links)
    stop = dev.wait_for_log(r"PAGE_STOP url=\S*/whoami success=(\w+)", 60)
    seen = backend.app_saw(rf"GET /whoami host=127\.0\.0\.1:{backend.app_port}")
    step("9 direct (loopback)", stop and stop.group(1) == "true" and seen,
         "testapp saw Host: 127.0.0.1" if seen else "no direct request seen")
    dev.save_log("direct-loopback")
    # A new process: the master secret must have been read back, or
    # pairing again would have been refused.
    info["identity_persisted"] = "master secret loaded" in dev.log()


def test_direct_internet(args, dev, backend, step):
    if args.no_internet:
        pytest.skip("--no-internet")
    dev.launch(url="https://example.com/", add=backend.links)
    title = dev.wait_for_log(r"TITLE (Example Domain)", 60)
    step("9 direct (internet)", title, "title: Example Domain" if title else "page didn't load")
    dev.save_log("direct-internet")


def test_fail_closed(dev, backend, step):
    """1B. No config ever reaches the extension, so *.alt loads must error
    rather than go direct. The tunnel still runs, so this also shows the
    extension, not a missing proxy, is what holds the request back."""
    dev.launch(url=f"https://{backend.app_host}/?failclosed", skip_config=True, add=backend.links)
    failed = dev.wait_for_log(
        rf"(LOAD_ERROR uri=https://{re.escape(backend.app_host)}/\?failclosed.*"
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
    step("1B fail closed without config", ok and not leaked, detail)
    dev.save_log("fail-closed")
