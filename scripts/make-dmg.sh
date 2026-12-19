#!/bin/sh
# Build a macOS .app bundle and a compressed DMG around the release binary.
#
# Usage (from the repo root, on macOS, after `cargo build --release`):
#   scripts/make-dmg.sh
#
# Environment overrides:
#   APP_BINARY  path to the built `one-place` binary
#               (default: target/release/one-place)
#   VERSION     version stamped into Info.plist and the DMG name
#               (default: the `crates/app` Cargo version)
#   OUTPUT      DMG destination path (default: dist/OnePlace-$VERSION.dmg)
#
# The DMG ships an unsigned (ad-hoc signed) app: the binary is linked on
# Apple Silicon, which applies an ad-hoc signature automatically. Installs
# via `install.sh` (curl) never pick up a quarantine xattr, so no
# notarization is required for that path. See docs/decisions/0006.
set -eu

APP_NAME="One Place"
BUNDLE_ID="com.waelrabah.one-place"
EXECUTABLE="one-place"
MIN_MACOS="11.0"

repo_root=$(cd "$(dirname "$0")/.." && pwd)
cd "$repo_root"

if [ "$(uname -s)" != "Darwin" ]; then
    echo "error: make-dmg.sh must run on macOS (hdiutil required)" >&2
    exit 1
fi

APP_BINARY=${APP_BINARY:-target/release/one-place}
VERSION=${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' crates/app/Cargo.toml | head -n 1)}
OUTPUT=${OUTPUT:-dist/OnePlace-$VERSION.dmg}

if [ ! -x "$APP_BINARY" ]; then
    echo "error: $APP_BINARY not found — run \`cargo build --release\` first" >&2
    exit 1
fi
if ! command -v hdiutil >/dev/null 2>&1; then
    echo "error: hdiutil not found" >&2
    exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

app_dir="$stage/$APP_NAME.app"
mkdir -p "$app_dir/Contents/MacOS"

# --- Info.plist -------------------------------------------------------------
cat > "$app_dir/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleIdentifier</key>
    <string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key>
    <string>$EXECUTABLE</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>LSMinimumSystemVersion</key>
    <string>$MIN_MACOS</string>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.productivity</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
PLIST

cp "$APP_BINARY" "$app_dir/Contents/MacOS/$EXECUTABLE"

# Drag-to-install affordance in Finder: a symlink to /Applications next to
# the bundle in the DMG root.
ln -s /Applications "$stage/Applications"

echo "==> bundled $app_dir (v$VERSION)"
echo "==> writing $OUTPUT"
mkdir -p "$(dirname "$OUTPUT")"
rm -f "$OUTPUT"
hdiutil create \
    -volname "$APP_NAME" \
    -srcfolder "$stage" \
    -format UDZO \
    -ov \
    "$OUTPUT" >/dev/null

# Integrity check: mount, validate the bundle and plist, verify checksums.
verify_dir="$stage/verify"
mkdir -p "$verify_dir"
hdiutil attach -readonly -nobrowse -mountpoint "$verify_dir" "$OUTPUT" >/dev/null
mounted_app="$verify_dir/$APP_NAME.app"
plutil -lint "$mounted_app/Contents/Info.plist"
test -x "$mounted_app/Contents/MacOS/$EXECUTABLE"
hdiutil detach "$verify_dir" -quiet >/dev/null

hdiutil verify "$OUTPUT" >/dev/null

echo "==> $OUTPUT ($(du -h "$OUTPUT" | cut -f1 | tr -d ' '))"
