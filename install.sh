#!/bin/sh
# One Place — macOS installer (curl-entry).
#
# Install the latest release (public repo):
#   curl -fsSL https://raw.githubusercontent.com/WaelRabah/one_place/main/install.sh | sh
#
# While the repo is private, GitHub needs a token for both the script
# and its API calls — gh's token goes on both (requires the gh CLI):
#   curl -fsSL -H "Authorization: Bearer $(gh auth token)" \
#     https://raw.githubusercontent.com/WaelRabah/one_place/main/install.sh \
#     | GH_TOKEN="$(gh auth token)" sh
#
# Install a specific release (public repo):
#   curl -fsSL https://raw.githubusercontent.com/WaelRabah/one_place/main/install.sh | ONE_PLACE_VERSION=v0.1.0 sh
#
# What it does: resolves the release via the GitHub API (no jq needed),
# downloads its DMG to a temp directory, checks its SHA-256 when the
# release ships checksums, mounts it read-only, copies "One Place.app"
# into /Applications (replacing any older copy) and detaches. curl does
# not attach a quarantine xattr, so Gatekeeper does not block the
# installed app (see docs/decisions/0006).
set -eu

REPO="WaelRabah/one_place"
APP_NAME="One Place"
DEST_DIR="${ONE_PLACE_DEST:-/Applications}"

log()  { printf '==> %s\n' "$1"; }
die()  { printf 'error: %s\n' "$1" >&2; exit 1; }

# --- GitHub credentials (needed while the repo is private) ------------------
# GH_TOKEN / GITHUB_TOKEN / the gh CLI, whichever is available; harmless
# on a public repo. This is the only reason the installer needs auth.
auth_header=""
token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
if [ -z "$token" ] && command -v gh >/dev/null 2>&1; then
    token=$(gh auth token 2>/dev/null || true)
fi
[ -n "$token" ] && auth_header="Authorization: Bearer $token"

# curl with the auth header attached when we have a token.
gh_curl() {
    if [ -n "$auth_header" ]; then
        curl -fSL --progress-bar -H "$auth_header" "$@"
    else
        curl -fSL --progress-bar "$@"
    fi
}

[ "$(uname -s)" = "Darwin" ] || die "One Place is distributed as a macOS DMG; this installer needs macOS."
command -v curl >/dev/null 2>&1 || die "curl not found."
command -v hdiutil >/dev/null 2>&1 || die "hdiutil not found."
[ -d "$DEST_DIR" ] || die "destination directory $DEST_DIR does not exist."
[ -w "$DEST_DIR" ] || die "no write permission for $DEST_DIR (try with sudo, or set ONE_PLACE_DEST)."

# --- resolve the release tag --------------------------------------------------
if [ -n "${ONE_PLACE_VERSION:-}" ]; then
    tag="$ONE_PLACE_VERSION"
else
    log "looking up the latest release of $REPO"
    tag=$(gh_curl -s "https://api.github.com/repos/$REPO/releases/latest" \
        | tr ',' '\n' | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$tag" ] || die "could not resolve the latest release (rate-limited, or a private repo without a token? set GH_TOKEN, or ONE_PLACE_VERSION to a tag)."
fi
log "release: $tag"

# --- find the DMG asset URL ----------------------------------------------------
log "locating the macOS DMG"
dmg_url=$(gh_curl -s "https://api.github.com/repos/$REPO/releases/tags/$tag" \
    | tr ',' '\n' | grep -o 'https://[^"]*\.dmg' | head -n 1)
[ -n "$dmg_url" ] || die "no DMG asset found on release $tag."

# --- download, mount, install ------------------------------------------------
tmp=$(mktemp -d)
trap 'hdiutil detach "$mount_dir" -quiet >/dev/null 2>&1 || true; rm -rf "$tmp"' EXIT

log "downloading $dmg_url"
dmg_file="$tmp/$(basename "$dmg_url")"
gh_curl -o "$dmg_file" "$dmg_url"

log "verifying checksum (when the release ships one)"
shasums_url="$(dirname "$dmg_url")/SHASUMS256.txt"
if gh_curl -s -o "$tmp/SHASUMS256.txt" "$shasums_url"; then
    (cd "$tmp" && shasum -a 256 -c SHASUMS256.txt >/dev/null 2>&1) \
        || die "checksum mismatch for the downloaded DMG."
fi

log "mounting"
mount_dir="$tmp/mount"
mkdir -p "$mount_dir"
hdiutil attach -readonly -nobrowse -mountpoint "$mount_dir" "$dmg_file" >/dev/null
[ -d "$mount_dir/$APP_NAME.app" ] || die "the DMG does not contain $APP_NAME.app."

log "installing to $DEST_DIR"
if [ -d "$DEST_DIR/$APP_NAME.app" ]; then
    rm -rf "$DEST_DIR/$APP_NAME.app"
fi
cp -R "$mount_dir/$APP_NAME.app" "$DEST_DIR/"
hdiutil detach "$mount_dir" -quiet >/dev/null

log "installed: $DEST_DIR/$APP_NAME.app (version $tag)"
log "open it with:  open -a \"$APP_NAME\""
