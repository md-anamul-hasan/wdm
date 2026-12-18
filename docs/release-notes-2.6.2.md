## WDM 2.6.2

Security maintenance release. The app and the browser extension are both **2.6.2**. Install over any 2.x version: your download list, settings and saved cookies carry over unchanged.

### What is new
- **Patched dependencies.** `serde_json` 1.0.157, `url` 2.5.9 and `cookie` 0.18.4 fix RUSTSEC-2026-0649, -0650, -0659, -0592 and -0594 (stack overflow and validation issues on untrusted input).
- **UI build tool.** Vite 6.4.6 fixes the dev-server advisory GHSA-p4f5-76q4-ffq7. The shipped app never runs that server.
- No change to downloads, settings files, permissions or the browser protocol.

### Checked before release
Rust format, lint (warnings as errors) and the full test suite; 21 extension tests; UI build; `cargo audit` shows no vulnerabilities. Not tested: Firefox, and code signing (the builds are unsigned).
