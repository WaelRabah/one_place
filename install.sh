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

log() { printf '==> %s\n' "$1"; }
die() { printf 'error: %s\n' "$1" >&2; exit 1; }

# --- GitHub credentials (needed while the repo is private) ------------------
# GH_TOKEN / GITHUB_TOKEN / the gh CLI, whichever is available; harmless
# on a public repo. This is the only reason the installer needs auth.
auth_header=""
token="${GH_TOKEN:-${GITHUB_TOKEN:-}}"
if [ -z "$token" ] && command -v gh >/dev/null 2>&1; then
    token=$(gh auth token 2>/dev/null || true)
fi
[ -n "$token" ] && auth_header="Authorization: Bearer $token"

# curl for GitHub JSON APIs, authenticated when we have a token.
api_curl() {
    if [ -n "$auth_header" ]; then
        curl -fsSL -H "$auth_header" "$@"
    else
        curl -fsSL "$@"
    fi
}

# Download a release asset: via the API asset endpoint when
# authenticated (the only route that works for private repos), via
# the public browser URL otherwise.
asset_curl() { # $1 api asset url   $2 browser url   $3 destination
    if [ -n "$token" ]; then
        curl -fsL --progress-bar -H "$auth_header" \
            -H "Accept: application/octet-stream" "$1" -o "$3"
    else
        curl -fSL --progress-bar "$2" -o "$3"
    fi
}

[ "$(uname -s)" = "Darwin" ] || die "One Place is distributed as a macOS DMG; this installer needs macOS."
command -v curl >/dev/null 2>&1 || die "curl not found."
command -v hdiutil >/dev/null 2>&1 || die "hdiutil not found."
[ -d "$DEST_DIR" ] || die "destination directory $DEST_DIR does not exist."
[ -w "$DEST_DIR" ] || die "no write permission for $DEST_DIR (try with sudo, or set ONE_PLACE_DEST)."

tmp=$(mktemp -d)
trap 'hdiutil detach "${mount_dir:-}" -quiet >/dev/null 2>&1 || true; rm -rf "$tmp"' EXIT

# --- resolve the release tag -------------------------------------------------
if [ -n "${ONE_PLACE_VERSION:-}" ]; then
    tag="$ONE_PLACE_VERSION"
else
    log "looking up the latest release of $REPO"
    tag=$(api_curl "https://api.github.com/repos/$REPO/releases/latest" \
        | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$tag" ] || die "could not resolve the latest release (rate-limited, or a private repo without a token? set GH_TOKEN, or ONE_PLACE_VERSION to a tag)."
fi
log "release: $tag"

# --- find the DMG asset ------------------------------------------------------
# The API returns pretty-printed JSON; each asset block carries its
# "url" (API endpoint), "name" and "browser_download_url" in order.
# This awk walk pairs them and prints: the API url, the browser url,
# and the file name — for the asset whose name matches $2.
find_asset() { # $1 release.json path   $2 file-name match (regex)
    awk -v want="$2" '
        /"url": .*releases\/assets\// {
            api = $0; sub(/.*"url": *"/, "", api); sub(/".*/, "", api)
        }
        /"name":/ {
            nm = $0; sub(/.*"name": *"/, "", nm); sub(/".*/, "", nm)
        }
        /"browser_download_url":/ {
            br = $0; sub(/.*"browser_download_url": *"/, "", br); sub(/".*/, "", br)
            if (nm ~ want) { print api; print br; print nm; exit }
        }
    ' "$1"
}

log "locating the macOS DMG"
release_json="$tmp/release.json"
api_curl "https://api.github.com/repos/$REPO/releases/tags/$tag" > "$release_json"
dmg_urls=$(find_asset "$release_json" '\.dmg$')
[ -n "$dmg_urls" ] || die "no DMG asset found on release $tag."
dmg_api_url=$(printf '%s\n' "$dmg_urls" | sed -n 1p)
dmg_browser_url=$(printf '%s\n' "$dmg_urls" | sed -n 2p)
dmg_name=$(printf '%s\n' "$dmg_urls" | sed -n 3p)

# --- download, verify, install ------------------------------------------------
log "downloading $dmg_name"
dmg_file="$tmp/$dmg_name"
asset_curl "$dmg_api_url" "$dmg_browser_url" "$dmg_file"

sums_urls=$(find_asset "$release_json" '^SHASUMS256\.txt$')
if [ -n "$sums_urls" ]; then
    log "verifying SHA-256"
    sums_api_url=$(printf '%s\n' "$sums_urls" | sed -n 1p)
    sums_browser_url=$(printf '%s\n' "$sums_urls" | sed -n 2p)
    asset_curl "$sums_api_url" "$sums_browser_url" "$tmp/SHASUMS256.txt"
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
