"""The browser checks in desktop Firefox (check.py desktop), via
geckodriver, with `kith socks` here as the proxy. The extension is loaded
as a temporary add-on with the proxy config baked into config.js, and the
runner sets the prefs the app sets. Each page's checks are steps of its
test; check 9 (non-.alt traffic bypasses the proxy) is done here by
navigation."""

import json
import shutil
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
