# Releasing

Releases come from CI's builds. On every push to `main`, CI
(`.github/workflows/ci.yml`) builds the unsigned release APK, runs the unit
tests, and builds it a second time from a clean clone elsewhere to check
the two are identical; it keeps that APK for 30 days. When a `vX.Y.Z` tag
is pushed, `.github/workflows/release.yml` checks the tag against the app's
version, finds that CI run for the tagged commit, signs its APK with the
release key from the `release` environment's secrets (no build: the key
never meets Gradle), verifies the signature and makes a **draft** GitHub
release with `kith-X.Y.Z.apk` and `SHA256SUMS`. Write the notes, then
publish the draft.

The same tag builds the Mac app at that version on a macOS runner, and
signs it in a job of its own with the [Mac identity](#the-mac-app), so the
key never meets Xcode either: `kith-X.Y.Z-mac.zip` joins the draft.

## Cutting a release

1. In `android/app/build.gradle.kts`, set `versionName` to the new version and
   increase `versionCode` by one (Android refuses to update to a lower or
   equal `versionCode`). Both stay plain literals there.
   If dependencies changed since the last release, the licence notices
   must be up to date (CI checks; see [Licence notices](#licence-notices)).
2. Commit, and push to `main`. Wait for CI: the release needs its
   "Android build, unit tests" and "Reproducible APK" jobs to have passed
   (the emulator's checks don't hold it up).
3. Tag that commit and push the tag:

   ```sh
   git tag -a v0.2.0 -m "Kith 0.2.0"
   git push origin v0.2.0
   ```

4. When the Release workflow is done, review the draft release on GitHub,
   edit the notes and publish it.

If the tag doesn't match `versionName`, CI hasn't built that commit on
`main` (or not successfully, or more than 30 days ago: re-run its CI), or a
signing secret is missing, the workflow fails before signing. Delete the tag (`git push --delete origin
v0.2.0; git tag -d v0.2.0`), fix it and tag again.

## Licence notices

The APK carries the licences and notices of everything it's built from, in
`android/app/src/main/assets/licenses/` (About Kith → Open source licences):
the Rust crates compiled into the tunnel library for the Android targets
and the Rust standard library, the release build's Maven dependencies (and
the open source parts the Google Play services libraries list), JNA's
libffi, and Kith's own licence. GeckoView's own third-party licences are
in GeckoView itself (About Kith → Browser engine licences, `about:license`).

They're generated and committed, so the build needs nothing extra. When
dependencies change (`Cargo.lock`, `android/gradle/libs.versions.toml`, the
Rust toolchain), regenerate them and commit the result; CI fails while
they're out of date:

```sh
nix develop .#licenses -c scripts/update-licenses.sh
```

It uses cargo-about (`scripts/licenses/about.toml`: the accepted licences,
in order of preference), the `licenseReport` Gradle task (POMs) and
`scripts/licenses/generate.py`. A licence it doesn't know fails it: check
what the new dependency requires, then add the licence there. Code a crate
took from elsewhere is found by file name (NOTICE, third-party and nested
licence files) or listed in `CRATE_FILES`; components built into a Maven
artifact (libffi in JNA) are in `BUNDLED`, with their texts in
`scripts/licenses/`: check those when the dependency's version changes.

## The release key

Every update must be signed with the same key: if it's lost, users have to
uninstall the app (losing its data) to install a build signed with a new one.
Generate it once:

```sh
keytool -genkeypair -v -keystore kith-release.jks -storetype PKCS12 \
  -keyalg RSA -keysize 4096 -validity 10000 -alias kith \
  -dname "CN=Kith"
```

It asks for a password. PKCS12 keystores have one password for the store and
the key, so `KITH_KEYSTORE_PASSWORD` and `KITH_KEY_PASSWORD` are the same.
`-validity 10000` is about 27 years.

Back it up now, before using it: the `.jks` file and its password, in at
least two places that don't depend on this machine or on GitHub (a password
manager's file attachment, an encrypted offline drive). GitHub secrets can't
be read back, so they are not a backup. Never commit it (`.gitignore` skips
`*.jks`, `*.keystore` and `keystore.properties`).

Note the certificate's fingerprint; it's what users and F-Droid-style
verifiers compare against:

```sh
keytool -list -v -keystore kith-release.jks -alias kith | grep SHA256
```

## GitHub secrets

The Release workflow reads these secrets (repository secrets, or secrets of
the `release` environment, which the workflow uses; an environment can be
limited to `v*` tags under Settings → Environments):

| Secret | Value |
|---|---|
| `KITH_KEYSTORE_BASE64` | The `.jks` file, base64-encoded |
| `KITH_KEYSTORE_PASSWORD` | The keystore password |
| `KITH_KEY_ALIAS` | The key's alias (`kith` above) |
| `KITH_KEY_PASSWORD` | The key password (the keystore password for PKCS12) |

With the GitHub CLI, from the directory holding the keystore (`gh secret set`
reads the value from stdin or prompts, so it stays out of the shell history):

```sh
base64 < kith-release.jks | tr -d '\n' | gh secret set KITH_KEYSTORE_BASE64 --repo hansihe/kith
gh secret set KITH_KEYSTORE_PASSWORD --repo hansihe/kith
gh secret set KITH_KEY_ALIAS --repo hansihe/kith --body kith
gh secret set KITH_KEY_PASSWORD --repo hansihe/kith
```

Add `--env release` to each to store them in the environment instead.

Optionally, set the repository *variable* `KITH_CERT_SHA256` to the
certificate's SHA-256 fingerprint in lowercase hex without colons; the
workflow then fails if the APK was signed with any other certificate:

```sh
gh variable set KITH_CERT_SHA256 --repo hansihe/kith --body "$(
  keytool -exportcert -keystore kith-release.jks -alias kith | shasum -a 256 | cut -d" " -f1)"
```

## The Mac app

Kith.app is signed with a **self-signed** certificate, not a Developer ID
from Apple, and isn't notarized. That costs nothing, and keeps one identity
from release to release: macOS (the Keychain, privacy settings) knows a new
version as the same app, as long as the identity stays the same. What it
doesn't do is satisfy Gatekeeper, so whoever downloads it has to allow it
once per download (below). A Developer ID ($99 a year) and notarization
would remove that step; the bundles Kith makes for each app are signed
ad-hoc on the Mac either way ([design.md](design.md#app-bundles)).

Signing is `rcodesign` (in the Nix shells), which reads the key from the
file: nothing goes into a keychain, and macOS needn't trust the
certificate, which `codesign` would insist on.

**The identity**, once (keep the file and its password as safe as the
Android key: a release signed with another identity is another app to
macOS):

```sh
macos/new-signing-identity.sh ~/keys/kith-mac.p12    # asks for a password
```

It prints the certificate's SHA-1. **Secrets** for the Release workflow, as
for Android:

| Secret | Value |
|---|---|
| `KITH_MAC_P12_BASE64` | The `.p12` file, base64-encoded |
| `KITH_MAC_P12_PASSWORD` | Its password |

```sh
base64 < ~/keys/kith-mac.p12 | tr -d '\n' | gh secret set KITH_MAC_P12_BASE64 --repo hansihe/kith
gh secret set KITH_MAC_P12_PASSWORD --repo hansihe/kith
gh variable set KITH_MAC_CERT_SHA1 --repo hansihe/kith --body <the SHA-1>   # optional check
```

**A release from this Mac**, without CI (needs Xcode and rustup, see
[building.md](building.md#the-mac-app)):

```sh
KITH_MAC_P12=~/keys/kith-mac.p12 nix develop .#mac-release -c macos/release.sh 0.2.0
# asks for the password; writes dist/kith-0.2.0-mac.zip
```

**Installing it** (to pass on with the link):

1. Download the zip and open it: the Finder unpacks `Kith.app`.
2. Drag `Kith.app` into Applications.
3. Open it. macOS says it can't check it for malicious software; choose
   Done (not Move to Trash).
4. System Settings → Privacy & Security, near the bottom: "Kith was
   blocked…", **Open Anyway**, and confirm with your password or Touch ID.

Each newly downloaded version needs steps 3–4 again. Kith.app opened from
the Downloads folder, not yet moved, runs from a temporary copy that macOS
makes of it (App Translocation); it says so and asks to be moved.

## Signing locally

The release build signs when these are set as environment variables (or as
Gradle properties of the same names, e.g. in `~/.gradle/gradle.properties`):
`KITH_KEYSTORE` (path to the `.jks`), `KITH_KEYSTORE_PASSWORD`,
`KITH_KEY_ALIAS`, `KITH_KEY_PASSWORD`. Without them `assembleRelease` makes
`app-release-unsigned.apk`. Signing uses APK signature schemes v2 and v3
(minSdk 26 doesn't need v1).

```sh
cd android
KITH_KEYSTORE=~/keys/kith-release.jks KITH_KEY_ALIAS=kith \
  KITH_KEYSTORE_PASSWORD=... KITH_KEY_PASSWORD=... \
  ./gradlew --no-configuration-cache assembleRelease
"$ANDROID_HOME/build-tools/37.0.0/apksigner" verify --print-certs \
  app/build/outputs/apk/release/app-release.apk
```

(`--no-configuration-cache`: otherwise Gradle keeps the passwords, encrypted,
in `android/.gradle/`.)

## Reproducible builds

The unsigned release APK of a commit is the same byte for byte wherever it's
built with the same tools: the Rust library is built with its source paths
(checkout, `CARGO_HOME`, target dir, toolchain) remapped to fixed names, and
the APK carries no Google dependency-info blob. Check it with

```sh
nix develop .#android -c scripts/check-reproducible.sh [<commit>]
```

which builds the commit twice, from clones at different paths with different
`CARGO_HOME`s and target dirs, and compares the APKs. With `--against <apk>`
it builds only the second clone and compares with an APK already built from
that commit; with `--second` it only builds the second clone. CI does the
two builds in parallel jobs on every push to `main` and compares them.
If they differ, `nix run nixpkgs#diffoscope -- e2e/out/reproducible/a.apk
e2e/out/reproducible/b.apk` shows where.

A published APK is CI's build of the tag's commit plus a signature: the
release workflow signs it keeping its alignment, so every entry is as built.
To check one against the source, build the tag's commit, then compare
everything but the signature, e.g. with
[apksigcopier](https://github.com/obfusk/apksigcopier):
`apksigcopier compare --unsigned kith-X.Y.Z.apk app-release-unsigned.apk`.
The tool versions matter (the Nix shells pin all of them), not where they come
from: a build with rustup's Rust 1.99.1 and a plain SDK gave the same APK as
the Nix shell (once, on macOS; CI checks only Nix builds). The build host's OS
does matter: a macOS build differs from a Linux one in the Rust library's
layout (same contents, different order). Releases are built on x86_64 Linux,
so verify them there.

## Building without Nix

Nix is only the easy way to get the tools. Gradle needs:

- JDK 21 (`JAVA_HOME` or `java` on `PATH`).
- Android SDK (`ANDROID_HOME`, or `sdk.dir` in `android/local.properties`)
  with `platforms;android-37.2`, `build-tools;37.0.0` and
  `ndk;29.0.14206865`. AGP installs missing ones itself if the SDK is
  writable and its licences are accepted (`sdkmanager --licenses`).
- [rustup](https://rustup.rs): `rust-toolchain.toml` pins Rust 1.99.1 and
  the Android targets, which rustup installs on first use.
- [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) 4.x:
  `cargo install cargo-ndk --version ^4.1 --locked`.
- git, and a C compiler for the host (Xcode command line tools on macOS,
  `build-essential` on Debian/Ubuntu) for build scripts and uniffi-bindgen.

Gradle runs `cargo` from `PATH`, else `~/.cargo/bin/cargo` (`$CARGO_HOME`);
`-Pkith.cargo=/path/to/cargo` overrides it. The NDK is the one AGP picks from
`ndkVersion`, handed to cargo-ndk as `ANDROID_NDK_HOME`. Then:

```sh
cd android && ./gradlew assembleRelease
```
