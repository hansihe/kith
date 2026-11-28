"""The browser checks in desktop Firefox (check.py desktop), via
geckodriver, with `kith socks` here as the proxy. The extension is loaded
as a temporary add-on with the proxy config baked into config.js, and the
runner does what its experiment API does in the app: sets the prefs the
app sets, and has the profile trust the proxy's CA (NSS certutil). Each
page's checks are steps of its test; check 9 (non-.alt traffic bypasses
the proxy) is done here by navigation."""

import base64
import json
import shutil
import subprocess
import time

import pytest

from kith_e2e import Backend, build_xpi, report_stats, tunnel_stats

OUT = "desktop"


@pytest.fixture(scope="module")
def backend(args, out, info):
    with Backend(out, transport=args.transport, socks=True, signed_app=args.signed_app) as backend:
        yield backend
        report_stats(tunnel_stats(backend.socks_text()), info)


@pytest.fixture(scope="module")
def prompts(info):
    """Browser prompts (the insecure form submission warning, say), which
    WebDriver dismisses: recorded, as the page can't see them."""
    prompts = []
    yield prompts
    info["prompts"] = prompts
    for text in prompts:
        print(f"  PROMPT (dismissed): {text}")


@pytest.fixture(scope="module")
def driver(args, out, backend, info):
    from selenium import webdriver
    from selenium.webdriver.firefox.options import Options
    from selenium.webdriver.firefox.service import Service

    if not (args.extension and args.firefox):
        pytest.exit("desktop needs --extension and --firefox", returncode=2)
    xpi = build_xpi(args.extension, backend.proxy, out)
    opts = Options()
    opts.profile = trusting_profile(out / "profile", backend.proxy["ca"])
    opts.binary_location = args.firefox
    if not (args.headed or args.keep_open):
        opts.add_argument("-headless")
    prefs = {
        # Harness-only: show raw JSON so check 9 can read /whoami.
        "devtools.jsonview.enabled": False,
        # What the app sets (Engine.prefs in the Android app).
        "network.http.max-persistent-connections-per-server": 32,
    }
    prefs.update(dict(args.pref))
    for name, value in prefs.items():
        opts.set_preference(name, value)
    info.update(transport=args.transport, prefs=prefs)

    driver = webdriver.Firefox(
        service=Service(executable_path=shutil.which("geckodriver"),
                        log_output=str(out / "geckodriver.log")),
        options=opts)
    try:
        caps = driver.capabilities
        print(f"{caps.get('browserName')} {caps.get('browserVersion')}; prefs: {prefs}")
        driver.install_addon(str(xpi), temporary=True)
        driver.set_page_load_timeout(60)
        yield driver
        if args.keep_open:
            input("Press Enter to close the browser… ")
    finally:
        driver.quit()


def trusting_profile(path, ca):
    """A new Firefox profile at `path` whose certificate database trusts
    `ca` (base64 DER) for TLS servers, as the extension's trustCa does."""
    certutil = shutil.which("certutil")
    if not certutil:
        pytest.exit("desktop needs NSS's certutil (nss.tools; in the dev shell)", returncode=2)
    shutil.rmtree(path, ignore_errors=True)
    path.mkdir(parents=True)
    der = path.parent / "kith-ca.der"
    der.write_bytes(base64.b64decode(ca))
    db = f"sql:{path}"
    subprocess.run([certutil, "-N", "-d", db, "--empty-password"], check=True)
    subprocess.run([certutil, "-A", "-d", db, "-n", "Kith local CA", "-t", "C,,", "-i", str(der)], check=True)
    return str(path)


def page_results(args, driver, prompts, url, screenshot=None):
    """Loads `url` and waits for the page's report."""
    from selenium.common.exceptions import UnexpectedAlertPresentException

    driver.get(url)
    try:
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
        raise RuntimeError(f"page never reported results (see {screenshot})")
    finally:
        if screenshot:
            driver.save_screenshot(str(screenshot))


def page_steps(step, page):
    for c in page["checks"]:
        step(c["name"], c["ok"], c.get("detail", ""))


def test_page_checks(args, out, backend, driver, prompts, step):
    page = page_results(args, driver, prompts, backend.page_url, out / "checks.png")
    print(f"page: {page['url']}\nUA: {page['userAgent']}\n")
    page_steps(step, page)


def test_cross_app_page(args, backend, driver, prompts, step):
    """10c. A page outside .alt can't reach the apps."""
    page_steps(step, page_results(args, driver, prompts, backend.xapp_page_url))


def test_signed_app(args, out, backend, driver, prompts, step):
    """14. A signed app, served by `kith socks` from verified files."""
    page_steps(step, page_results(args, driver, prompts, backend.signed_page_url, out / "signed.png"))


def test_direct_loopback(backend, driver, step):
    """9. Hosts outside *.alt go direct."""
    driver.get(f"http://127.0.0.1:{backend.app_port}/whoami")
    body = driver.execute_script("return document.body.innerText")
    try:
        host = json.loads(body)["host"]
    except (ValueError, KeyError):
        step("9 direct (loopback)", False, body[:200])
        return
    step("9 direct (loopback)", host == f"127.0.0.1:{backend.app_port}", f"Host: {host}")


def test_direct_internet(args, driver, step):
    if args.no_internet:
        pytest.skip("--no-internet")
    driver.get("https://example.com/")
    step("9 direct (internet)", "Example" in driver.title, f"title: {driver.title!r}")


def socks_connect(proxy, username, host, port=443):
    """A SOCKS5 CONNECT to `host` through `kith socks` as `username`; the
    reply code (0 succeeded, 2 not allowed), or None if auth failed."""
    import socket

    with socket.create_connection(("127.0.0.1", proxy["port"]), timeout=30) as s:
        s.sendall(b"\x05\x01\x02")
        assert s.recv(2) == b"\x05\x02"
        user, password = username.encode(), proxy["password"].encode()
        s.sendall(bytes([1, len(user)]) + user + bytes([len(password)]) + password)
        if s.recv(2) != b"\x01\x00":
            return None
        name = host.encode()
        s.sendall(b"\x05\x01\x00\x03" + bytes([len(name)]) + name + port.to_bytes(2, "big"))
        return s.recv(10)[1]


def test_tunnel_per_app(backend, step):
    """10d. The tunnel itself, without the extension: the SOCKS username
    names the app, and reaches that app's host and its backends only."""
    proxy = backend.proxy
    app, other, mine = backend.app_host, backend.other_host, backend.backend_host
    cases = [
        (app, app, 0), (app, mine, 0),
        (other, app, 2), (other, mine, 2), (app, other, 2),
        ("127.0.0.1", app, 2), (mine, mine, 2),
    ]
    got = [(user, host, socks_connect(proxy, user, host)) for user, host, _ in cases]
    wrong = [f"{user[:8]}→{host[:8]}: {code}" for (user, host, code), (_, _, want) in zip(got, cases)
             if code != want]
    step("10d tunnel: each app's username reaches its own hosts only", not wrong,
         "; ".join(wrong) or f"{len(cases)} cases")
