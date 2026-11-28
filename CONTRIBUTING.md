# Contributing

Issues and pull requests are welcome. Kith is pre-alpha, so for anything
large, open an issue first to talk about it.

## Before a pull request

In the dev shell (`nix develop`; see [docs/building.md](docs/building.md)):

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
node --test extension-test/*.test.js
(cd android && ./gradlew verifyRoborazziDebug)   # unit and screen tests, screenshots
nix run .#desktop-check     # or e2e/run.sh desktop: no Nix build
```

CI runs these too, plus a release build of the APK and the licence check.

- **Changed the app, the extension or the tunnel?** Run the device checks on
  a phone or the emulator: `nix run .#device-check` (or `e2e/run.sh
  device`, without the Nix build), and `--ui` or
  `--network` if you touched screens or connection handling
  ([docs/testing.md](docs/testing.md)). Say in the pull request which ones
  you ran, and where.
- **Changed dependencies** (`Cargo.lock`, `android/gradle/libs.versions.toml`,
  the Rust toolchain)? Regenerate the licence notices and commit them:
  `nix develop .#licenses -c scripts/update-licenses.sh`.
- **Changed what pages see** (`window.kith`, events, stream behaviour)?
  Update [`web/kith.d.ts`](web/kith.d.ts), the contract.
- **Changed behaviour described in [docs/](docs)?** Update the docs in the
  same pull request.

New files have to be added to git before `nix run` or `nix build` sees them.

## License

Unless you say otherwise, contributions are licensed under the project's
terms: either Apache-2.0 or MIT, at the user's option.
