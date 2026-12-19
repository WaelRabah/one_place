# ADR 0006: Distribution — CI-built unsigned DMG installed via curl

**Status:** Accepted (post-plan follow-up)
**Context:** The plan covered steps 1–17 (implementation) but not
packaging. The ask: CI builds the app's DMG, and users install it
from the terminal with `curl`. ADR 0001 pinned Iced on macOS;
the app is a plain Rust binary with no Xcode project, so nothing
produces a `.app` bundle today.

## Decision

1. **`scripts/make-dmg.sh` builds the bundle, not Xcode.** The
   script wraps the `cargo build --release` binary in a
   hand-written `One Place.app` (Info.plist, bundle id
   `com.waelrabah.one-place`, `LSMinimumSystemVersion` 11.0) and
   packs it with `hdiutil create -format UDZO`, plus an
   `/Applications` symlink for drag installs in Finder. It then
   verifies its own output: `plutil -lint` the plist, check the
   binary is executable, `hdiutil verify` the checksums.
   *Rejected:* `cargo-bundle`/`cargo-packager` — another moving
   dependency to pin and debug for ~60 lines of POSIX sh we can
   read and run locally.

2. **Ad-hoc / no code signing, no notarization.** The binary is
   linked on Apple Silicon, which applies an ad-hoc signature
   automatically; the DMG is otherwise unsigned. The install path
   is `curl … | sh` (see 3): plain `curl` does **not** attach the
   `com.apple.quarantine` extended attribute (that is set by GUI
   download paths through LaunchServices), so Gatekeeper does not
   block the curl-installed app and no Apple developer certificate
   or notarization is required for v1.
   *Rejected:* paid signing/notarization now — a distribution
   identity can be slotted into `make-dmg.sh` (single `codesign`
   step) when the app goes public; *rejected* shipping a zip of
   the bare binary — the ask is a DMG, and a bundle is what macOS
   users expect in `/Applications`.

3. **`install.sh` at the repo root is the curl entry point.**
   `curl -fsSL <raw.githubusercontent>/install.sh | sh` resolves
   the latest GitHub release via the public API (no `jq`),
   downloads its DMG to a temp dir, mounts it read-only, copies
   `One Place.app` into `/Applications` (replacing an older copy)
   and detaches. `ONE_PLACE_VERSION=v0.1.0` pins a tag. The script
   is POSIX `sh`, fails on any error (`set -eu`), and refuses to
   run off macOS.

4. **CI (`ci.yml`) gains two macOS jobs.** `dmg` builds the
   release binary and runs `make-dmg.sh` on every push to `main`
   (artifact upload keeps the DMG downloadable per run); on `v*`
   tags a `release` job repackages with the tag's version number
   and publishes a GitHub Release with the DMG plus a
   `SHASUMS256.txt`, using the preinstalled `gh` CLI (no
   third-party release action). The `check` job additionally
   `sh -n`-lints both shell scripts on every matrix OS.
   *Rejected:* a separate release workflow file and
   `softprops/action-gh-release` — one file is easier to reason
   about, and `gh` is first-party to the runner.

## Consequences

- Installing is one terminal command, documented in the README.
- Drag-to-`/Applications` works from Finder too (the DMG carries
  the symlink).
- Local debugging of packaging is `scripts/make-dmg.sh` away, and
  the script's self-verification runs identically in CI and on a
  laptop.
- Switching to signed + notarized releases later means: add a
  `codesign --options runtime` step, `xcrun notarytool submit`,
  and keep everything else unchanged.
