# Testing

| What | Command | Time (roughly) |
|---|---|---|
| Rust tests, lints | `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --all --check` | a few minutes on a cold build |
| Extension unit tests | `node --test extension-test/*.test.js` | a second |
| App unit and screen tests (JVM) | `cd android && ./gradlew verifyRoborazziDebug` (`testDebugUnitTest` without the screenshots) | seconds, after the app's build |
| Browser checks in desktop Firefox | `nix run .#desktop-check` | under a minute |
| Browser checks in the app | `nix run .#device-check` | under a minute per suite |
| The app's own screens | `nix run .#device-check -- --ui` | about 5 minutes, plus the build |
| Connection status under network trouble | `nix run .#device-check -- --network` | several minutes |
| Reproducible APK | `nix develop .#android -c scripts/check-reproducible.sh` | two release builds |
| Licence notices up to date | `nix develop .#licenses -c scripts/update-licenses.sh`, then `git status` | a few minutes |

While working, `e2e/run.sh` runs the end-to-end checks without the Nix
build ([below](#a-quicker-loop-e2erunsh)).

CI runs the Rust checks, the extension's and the app's unit tests, `desktop-check`, a release build and the licence
check on every push and pull request, and on pushes to `main` a second build
to compare the release build with
([`.github/workflows/ci.yml`](../.github/workflows/ci.yml)).
The device checks run on the flake's emulator in CI's emulator job
(x86_64 Linux with KVM), with the debug APK the Android job built: on pull
requests and pushes to `main` the page checks and the UI sections marked
`smoke` (`-m smoke`), nightly every UI section and the network checks. Logs, screenshots and JUnit reports are
its `device-checks` artifact. A phone still needs a run by hand.

## Extension unit tests

[`extension-test/`](../extension-test) runs
[`extension/background.js`](../extension/background.js) under Node's own
test runner, against a fake `browser`: which requests to `.alt` hosts the
cross-app rule lets out, that both checks fail closed, the wait for the
app's config, `window.kith`'s registrations and views, and
`kith.addBackend`'s requests. No dependencies; `nix flake check` runs them
too (`checks.extension`). They live outside `extension/`, which ships in
the app as it is.

## App unit tests

[`android/app/src/test`](../android/app/src/test) has the app's JVM tests
(JUnit 4), in seconds:

- **Logic** that doesn't need Android: how the list shows a signed app's
  updates, how a leave's target is worded. Where links go, manifest
  checks, the saved app list and the pages' views are the tunnel's, tested
  in tunnel-ffi (`cargo test`). Android's classes are stubs there that do nothing
  (`unitTests.isReturnDefaultValues`), so code under test takes strings
  and org.json (the real one, a test dependency) rather than `Uri` or
  `Context`.
- **The add flow** (`HomeModel`): links, probes, pairing again, another
  source for a signed app, adding and its failures, against a fake tunnel
  (`FakeAddBackend` behind the model's `AddBackend`).
- **Screens** under [Robolectric](https://robolectric.org) with Compose's
  test rule (`ScreensTest`): the leave prompt and the confirm sheet,
  including their buttons' arming delay, the list's statuses and App info.
  `Kith.showForTests` gives them a list, signed apps and connections
  without starting the tunnel. They run at 320 × 640 dp: under Robolectric
  a text field in a dialog never settles on wider screens.

Each screen test also takes a screenshot with
[Roborazzi](https://github.com/takahirom/roborazzi), kept in
`android/app/src/test/screenshots`:

```sh
./gradlew recordRoborazziDebug    # write them (after a change you meant)
./gradlew verifyRoborazziDebug    # fail on any difference
```

The ones committed are recorded on macOS. Text is drawn a little
differently on other systems, so CI only compares (`compareRoborazziDebug`)
and uploads the images that differ, with a picture of the difference, as
the `screenshots` artifact. On Linux, record your own first to compare
with.

## End-to-end checks

The end-to-end checks are pytest modules in [`e2e/`](../e2e), one per
mode, run by [`e2e/check.py`](../e2e/check.py) through the flake so every
tool is pinned. Each starts the test app ([`crates/testapp`](../crates/testapp)) on
the host with two servers in front of it, one per origin, so the browser
sees two apps (`app` and `other`):

- by default, two `kith serve` processes in paired mode; the browser pairs
  through their `kith://add` links;
- with `--open`, two `dumbpipe listen-tcp` endpoints, added by their bare
  tickets.

A Gecko browser routes `*.alt` through the tunnel and loads the check page,
and the runner collects the results. The links are short (relay only), so
the host and the device need internet.

Each test is a section of a mode (a page, or a part of the app such as its
dialogs), and records steps: each is printed as it happens and reported as
a subtest, and the test fails if one does but carries on to its next step.
An exception ends just that test; on a device the screen and logcat are
saved as `failure-<test>.*`. Everything after the mode is passed to pytest:

```sh
nix run .#device-check -- --ui -k dialogs            # one section
nix run .#device-check -- --ui -k "not lifecycle"    # all but one
nix run .#device-check -- --ui --collect-only -q     # the sections
nix run .#device-check -- --ui -x --junitxml out.xml # stop at a failure; a report
```

The UI sections leave the apps as they found them, and the ones that need
both apps add them if an earlier section didn't. Timings and connect
times go to `info.json` in the mode's output directory, beside the
screenshots and logs.

### The page checks

| Check | What it proves |
|---|---|
| 1 | page and assets load |
| 2 | `isSecureContext` is true (the page is `https://<id>.alt`, TLS ended by the tunnel) |
| 3a–3d | POST JSON (200 KB), PUT binary (1 MiB), multipart `fetch` (1 MiB), HTML form post |
| 4 | WebSocket (`wss:`) echo, text and 64 KiB binary |
| 5 | a service worker registers and controls the page |
| 6 | `crypto.subtle` works |
| 7 | a `Secure` cookie round trip |
| 8a, 8b | images, relative and absolute |
| x | EventSource, `sendBeacon` |
| 9 | non-`.alt` traffic bypasses the proxy (loopback, and example.com unless `--no-internet`) |
| 10a–10c | 17 kinds of request to the other app are refused, the same to the page's own app go through, and none from a page outside `.alt` arrive |
| 10d | (desktop) the tunnel alone, without the extension: each app's SOCKS username reaches the app's host and backend, and not the other app's (or a username that isn't an app) |
| 11 | `window.kith` reports the connection |
| 12 | a fetch succeeds beside 10 open EventSources (the connection limit) |
| 13a–13c | the other server as a backend of the app (`<other>.<app>.alt`, paired separately): the page's requests reach it but frames of it are refused, a credentialed CORS fetch with a preflight works, and `window.kith.backends` lists it (on the device) |
| 15a, 15b | what the app's server exposes (`dev-<app>.alt`, the test app again, through the hidden `kith serve --expose`): it loads in a frame of the app's page, none of the requests it, its nested `about:blank`, `srcdoc`, `blob:` and `data:` frames and its workers send at the app arrive (on the Mac, those that do must be `cross-site`, which the server's check refuses), its requests to itself do; and the app's page can't reach the other app's exposed host |
| 14a–14f | a signed app (`e2e/signed-app`, signed with a fresh key by `kith sign` and served over http on loopback): it loads in a secure context, serves its manifest, 404s unlisted files and gives navigations the fallback, reaches the other server as its backend, can't reach the iroh app, and (on the device) has `window.kith` without a `connection`, and `window.kith.update` with the manifest's version |

On a device, three more: the built-in extension is installed, and it set
the prefs and had Gecko trust the tunnel's CA through its experiment API.

### A quicker loop: `e2e/run.sh`

The flake's `desktop-check` and `device-check` build `kith` and the test
app in Nix, from scratch whenever a crate changes: minutes, plus the
workspace's tests. While working on a change, run the same checks with
binaries from cargo's incremental build instead (seconds to rebuild):

```sh
nix develop -c e2e/run.sh desktop
nix develop -c e2e/run.sh device --ui     # after ./gradlew installDebug
nix develop -c e2e/run.sh macos           # see macOS below
```

It takes the same options as below, `-k` included.

### desktop-check

```sh
nix run .#desktop-check                          # headless Firefox, paired mode
nix run .#desktop-check -- --open                # through dumbpipe
nix run .#desktop-check -- --headed --keep-open  # watch it, Enter to close
nix run .#desktop-check -- --pref name=value     # override a pref
```

Desktop Firefox (geckodriver) with the real extension, loaded as a
temporary add-on with the proxy settings baked in, and `kith socks` on the
host as the proxy. The runner sets the prefs the app would set, and makes
a profile that trusts the proxy's CA (NSS `certutil`, in the dev shell and
`desktop-check`). Logs, a
screenshot and `info.json` go to `e2e/out/desktop/` (`desktop-open/` with `--open`).

### macOS

```sh
nix develop -c e2e/run.sh macos                  # builds macos/ with Xcode first
nix develop -c e2e/run.sh macos --mac-no-build   # the Kith.app built last
```

The page checks in a Debug Kith.app's own app windows (WebKit), the agent
hosting the tunnel, against the test app behind two paired `kith serve`.
It starts from no debug Kith (agent unloaded, data, bundles and their
WebKit data removed; an installed release Kith isn't touched), hands
Kith.app the apps' `kith://add` links (which its add sheet confirms at
once, `KITH_TEST_AUTO_ADD`: the sheet's buttons aren't clicked) and the debug build's
`kith://debug-backend` links, waits for each app's bundle, and opens the
check pages in them. Check 12 (more than six connections per host) is a
known WebKit gap: reported, and failing only if it starts to pass. Then
`window.kith` live, as `--network` does on the phone (the page's media
queries at load: `(hover: hover)`, where the phone has none; the app's
server
killed and started again: unreachable within 20 s by the tunnel's log,
since the page can't report while its server is down, then `offline` and
`online` on a new connection in the page's log),
the offline screen (a page loaded while the app's server is down shows
it, and loads by itself once the server is back: the window's
`OFFLINE_SHOWN` and `OFFLINE_RECOVERED` in the tunnel's log), and
`kith.addBackend`: a page of the other app asks for the app's server
(a fresh invite), and the sheet is answered no and then yes with a name.
Then the dialogs page, as `--ui` does on the phone but without the
pickers WebKit draws itself (alert, confirm, prompt, the open panel
cancelled, a file uploaded, a popup, leaving a page; a reload of a
form's page is a GET in WebKit, so nothing asks), and downloads (an attachment, `<a download>`, a type WebKit can't
show, a blob, a name that's taken), into the control directory.
Needs Xcode; not in the flake.

The runner drives app windows from inside their process, not with the
pointer and keyboard: a debug build's window launched with
`KITH_TEST_CONTROL=<dir>` takes requests on a Unix socket there (find,
click or fill a control by its accessibility identifier, run a script in
the page, give the next file input its files or cancel the open panel;
see `macos/KithWindow/TestControl.swift`). Windows come to the
front without taking focus, and nothing needs Accessibility or Automation
permissions. XCUITest would take over the desktop instead: keep it for a
VM, if ever.

### device-check

**It clears Kith's data on the device (`pm clear`) before each run**, which
removes saved apps and the phone's identity. Don't run it on a phone whose
Kith apps you want to keep.

```sh
(cd android && ./gradlew installDebug)    # or --install path/to/app-debug.apk
nix run .#device-check                    # page checks, paired mode
nix run .#device-check -- --open          # through dumbpipe
nix run .#device-check -- --ui            # the app's own screens
nix run .#device-check -- --network       # connection status under network trouble
nix run .#device-check -- --serial emulator-5554   # pick a device
```

It needs the **debug** build, over USB (or the emulator); `--serial` picks
one if `adb devices` lists several. The app runs the tunnel itself; only the
test app's port is reversed over adb, for check 9. Output goes to
`e2e/out/device/`, `device-ui/` or `device-network/`, with screenshots for
`--ui` and `--network`.

- **Default:** the page checks in a debug-only test browser activity, with
  the links passed as intent extras.
- **`--ui`** drives the app through its own screens: About
  and the licence notices; adding apps by paste and by `kith://add` link;
  the page checks in an app window; a restart that reopens the saved app
  without a new invite; every web dialog and a file upload; the window
  surviving a killed content process and a killed app process; site data
  persisting and cleared by removal; the offline screen with a server
  stopped and its recovery; the not-paired screen after `kith serve remove`
  and pairing again from it; a signed app from a `.kith` file (installed,
  its info, updated by a newer file while its window is open, an older one
  and a file that isn't a bundle, after a restart, removed with its
  files); a signed app updating from a GitHub-style release source
  (installed from its link, a new release found from app info, fetched by
  ranges of its new entries and applied by the window's bar, an
  incomplete release explained in app info but not yet shown as failing
  in the list, a link with another source, the background job scheduled
  with its constraints and run once in a process of its own, through a
  debug-only receiver, as WorkManager won't run a periodic job early);
  manifests (names, icons, theme colours, standalone, the
  navigation bar override); Recents labels; pinned and recent shortcuts;
  and removal.
- **`--network`** checks the status pill, sheet, bar dot, offline screen,
  list and `window.kith` (and the page's media queries: no
  `(hover: hover)`) while it breaks things: a `kith serve` killed and
  restarted, airplane mode, Wi-Fi off with mobile data on, Kith
  force-stopped (the next connection must be direct, from remembered
  addresses), and the phone removed from a server. It changes the device's
  network settings and restores them at the end, also on failure.

The UI and network modes look at the screen through
[uiautomator2](https://github.com/openatx/uiautomator2), which pushes a
small server to the device (`/data/local/tmp/u2.jar`, run with
`app_process`; nothing is installed) and answers a look at the screen in
tens of milliseconds; `uiautomator dump` waits for the screen to go idle,
seconds while a web page is showing. Taps and keys go through `adb shell
input`.

### Emulator

Apple Silicon Macs and x86_64 Linux with KVM (CI's): the system image
(API 37.2, Google APIs, 16 KB pages) is the host's architecture.
Everything lives in `.emulator/` in the repository.

```sh
nix run .#emulator                       # boots headless, prints emulator-5554
adb -s emulator-5554 install -r android/app/build/outputs/apk/debug/app-debug.apk
nix run .#device-check -- --serial emulator-5554
nix run .#device-check -- --serial emulator-5554 --ui
nix run .#emulator -- --window           # with a window (stop it first if running)
nix run .#emulator -- status
nix run .#emulator -- stop
nix run .#emulator -- start --wipe       # reset its data
```

Every boot is a cold boot (about 10–20 s): snapshot loads crashed the
emulator. Its "direct" paths go through the host's own addresses, so it
doesn't test NAT traversal, and its networks all go through the host, so
Wi-Fi to mobile data is a change of interface, not of path. Real networks,
hole-punching and OEM quirks still need a phone.

## By hand

Serve an app in paired mode and use it through a proxy on the desktop
(`kith` is `nix run .#kith --` or `cargo run -p tunnel-cli --`):

```sh
nix run .#testapp &                      # or any web app on 127.0.0.1:3000
kith serve --upstream 127.0.0.1:3000 --state ./state --invite
kith serve invite --state ./state --qr   # another link
kith socks --identity ./phone.key --data-dir ./phone-data --add '<kith://add link>'
```

`kith socks` prints one JSON line with its port, password, hostnames and
CA (`ca`, base64 DER). It serves https only, with certificates from that
CA, and the SOCKS username is the app a request is for: its host, which
reaches that app and its backends. Then:

```sh
kith socks ... > socks.json   # keeps running; then, in another terminal:
python3 -c 'import base64, json; print(json.load(open("socks.json"))["ca"])' \
  | openssl base64 -d -A | openssl x509 -inform der -out kith-ca.pem
curl --cacert kith-ca.pem \
  --proxy 'socks5h://<app host>:<password>@127.0.0.1:<port>' 'https://<host>/'
```

Open mode works the same with `dumbpipe listen-tcp --host 127.0.0.1:3000`
and `kith socks --add <ticket>`.

## Reproducibility

```sh
nix develop .#android -c scripts/check-reproducible.sh [<commit>]
```

Builds the unsigned release APK of a commit twice, from clones at different
paths with different `CARGO_HOME`s and target dirs, and compares them byte
for byte. `--against <apk>` compares an APK built already with one build of
the commit (CI's way). See [releasing.md](releasing.md#reproducible-builds), also for
checking a published APK.

## Licence notices

```sh
nix develop .#licenses -c scripts/update-licenses.sh
git status android/app/src/main/assets/licenses
```

The APK ships the licences of everything it's built from. CI regenerates
them and fails if the result differs from what's committed. See
[releasing.md](releasing.md#licence-notices).
