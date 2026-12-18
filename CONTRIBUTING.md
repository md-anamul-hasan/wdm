# Contributing

## Setup
Rust (1.80+), Node 22 (the version CI uses) and Windows 10/11 to run the app (the core crate and its tests build on any OS). Read `.agents/AGENTS.md` first.

```
cd src-ui && npm ci && npm run build && cd ..   # the desktop crate embeds src-ui/dist, so build the UI first
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
node --test "tests/extension/*.test.mjs"
cargo audit                                      # no vulnerabilities; fix with `cargo update -p <crate>`
(cd src-ui && npm audit)
```

## Releasing
1. Bump the version everywhere it appears: `Cargo.toml`, `crates/wdm-desktop/tauri.conf.json`, `src-ui/package.json`, `extension/manifest.json`, `installer/wdm.iss`, `scripts/build-installer.ps1`, `scripts/package-release.ps1`; refresh both lockfiles and run `scripts/make-sbom.ps1`.
2. Add a `CHANGELOG.md` entry and **`docs/release-notes-X.Y.Z.md`**. `release.yml` fails at "Publish GitHub release" without that file.
3. Merge through a pull request with CI green, then tag `vX.Y.Z` on `master`. The tag runs `release.yml`, which tests, builds the installer and publishes `WDM-Setup`, the extension zip and `SHA256SUMS.txt`.
4. Smoke-test the published installer: verify the checksum, install over the previous version, then run `node scripts/qa/host.mjs <installed wdm-nativehost.exe>` and `WDM_EXE=<installed wdm-desktop.exe> node scripts/qa/e2e.mjs` (close WDM first; the single-instance pipe is shared).

## Rules
- Every bug fix ships with a regression test that fails without the fix. Engine tests use the in-process loopback servers in `crates/wdm-core/tests/common`; no internet in tests.
- Keep `wdm-core` free of UI/OS-specific code; preserve settings, `downloads.json` and `.wdm-state` compatibility (add fields, don't rename).
- Don't weaken security checks to make a test pass; don't add telemetry or network calls other than user-initiated downloads.
- Check a change to the window by driving the release exe, not only the Vite page (see `AGENTS.md`, rule 12).
- Release steps: see `docs/audit/RELEASE_AUDIT.md` and `docs/audit/OWNER_ACTION_PLAN.md`.

## Browser extension
Load `extension/` unpacked (Developer mode). Native host registration: `wdm-nativehost.exe --register [--extension-id <id>]`. Chrome Web Store ID: `flnbghmpkajibfdfhbcfhkcjkhlokfgi`.

## Store screenshots
The popup screenshots in `docs/media/screenshots` are committed. After changing `extension/popup.*`, regenerate them and rebuild the store images:

```
npm install --no-save playwright
node scripts/capture-extension-screens.mjs
.\scripts\make-store-media.ps1
```
