#!/usr/bin/env bash
set -euo pipefail

# Clean unsigned (ad-hoc signed) macOS installation for BurnOS.app.
#
# Why this script exists:
# macOS TCC binds Accessibility permission for unsigned (ad-hoc) apps to the
# bundle identifier (com.burnos.mac) AND the app's ad-hoc code directory hash
# (CDHash) and install path. Running a newly packaged build from dist/<num>/
# while an older copy exists in ~/Applications/BurnOS.app leaves a stale TCC
# entry whose toggle does not authorize the running build.
#
# This script installs one canonical copy to ~/Applications/BurnOS.app, sets
# clean permissions, strips local quarantine xattrs, applies a clean ad-hoc
# signature, verifies it strictly, resets stale Accessibility TCC state with
# Apple's official tccutil, and refreshes LaunchServices registration.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
BUNDLE_ID="com.burnos.mac"
DEST="${2:-$HOME/Applications/BurnOS.app}"

find_latest_bundle() {
    local latest=""
    local best_num=-1
    if [[ -d "$REPO_ROOT/dist" ]]; then
        for candidate in "$REPO_ROOT"/dist/*/BurnOS.app; do
            [[ -d "$candidate" ]] || continue
            local parent
            parent="$(basename "$(dirname "$candidate")")"
            if [[ "$parent" =~ ^[0-9]+$ ]] && (( parent > best_num )); then
                best_num="$parent"
                latest="$candidate"
            fi
        done
    fi
    printf '%s' "$latest"
}

SRC="${1:-$(find_latest_bundle)}"
if [[ -z "$SRC" || ! -d "$SRC" ]]; then
    echo "error: BurnOS.app bundle not found. Pass path as first argument or package into dist/<build>/BurnOS.app first." >&2
    exit 1
fi

for required in \
    "$SRC/Contents/MacOS/BurnOS" \
    "$SRC/Contents/Info.plist" \
    "$SRC/Contents/Resources/models/intent.pack" \
    "$SRC/Contents/Resources/models/qwen3.gguf"
do
    if [[ ! -f "$required" ]]; then
        echo "error: incomplete BurnOS.app bundle (missing $required)" >&2
        exit 1
    fi
done

echo "Installing BurnOS from: $SRC"
echo "Destination:            $DEST"

# Stop any running BurnOS instance cleanly before swapping the bundle.
if pgrep -x BurnOS >/dev/null 2>&1; then
    echo "Stopping running BurnOS process..."
    pkill -x BurnOS || true
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        pgrep -x BurnOS >/dev/null 2>&1 || break
        sleep 0.2
    done
fi

DEST_PARENT="$(dirname "$DEST")"
mkdir -p "$DEST_PARENT"
STAGING="$DEST_PARENT/.BurnOS.app.install.$$"
trap 'rm -rf "$STAGING"' EXIT

# Copy into a staging bundle next to the destination for an atomic swap.
rm -rf "$STAGING"
ditto "$SRC" "$STAGING"

# Normalize permissions so the bundle is never stuck at restrictive 0700 modes
# and all bundled executables retain execute bits.
chmod -R u+rwX,go+rX,go-w "$STAGING"
chmod 755 "$STAGING/Contents/MacOS/BurnOS"
[[ -f "$STAGING/Contents/Resources/obscura/obscura" ]] && chmod 755 "$STAGING/Contents/Resources/obscura/obscura"
if [[ -d "$STAGING/Contents/Resources/mnemosyne/bin" ]]; then
    chmod -R a+rX "$STAGING/Contents/Resources/mnemosyne/bin"
fi

# Strip quarantine/provenance xattrs from the local unsigned copy.
xattr -cr "$STAGING" 2>/dev/null || true

# Apply a clean ad-hoc signature to the outer app bundle (keeping it unsigned
# with no Developer ID certificate, while ensuring a valid CodeDirectory and
# sealed resources for macOS TCC).
codesign --force --sign - --identifier "$BUNDLE_ID" "$STAGING"
codesign --verify --deep --strict --verbose=2 "$STAGING"

# Swap atomically into the canonical install path.
rm -rf "$DEST"
mv "$STAGING" "$DEST"
trap - EXIT

# Clear stale Accessibility TCC entries from prior ad-hoc CDHashes so the next
# toggle in System Settings binds cleanly to this exact installed copy.
if command -v tccutil >/dev/null 2>&1; then
    echo "Resetting stale Accessibility permission entry for $BUNDLE_ID..."
    tccutil reset Accessibility "$BUNDLE_ID" || true
fi

# Refresh LaunchServices so macOS resolves BurnOS.app to the canonical install.
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [[ -x "$LSREGISTER" ]]; then
    "$LSREGISTER" -f "$DEST" >/dev/null 2>&1 || true
fi

# Warn if another BurnOS.app copy exists at the alternate Applications folder.
for alt in "/Applications/BurnOS.app" "$HOME/Applications/BurnOS.app"; do
    if [[ "$alt" != "$DEST" && -d "$alt" ]]; then
        echo "warning: another BurnOS.app exists at $alt; remove duplicates to avoid stale macOS Accessibility entries." >&2
    fi
done

BUILD_ID="unnumbered"
if [[ -f "$DEST/Contents/Resources/build-id.txt" ]]; then
    BUILD_ID="$(tr -d '\r\n' < "$DEST/Contents/Resources/build-id.txt")"
fi

echo
echo "Clean unsigned install complete."
echo "  App:      $DEST"
echo "  Build ID: $BUILD_ID"
echo "  Bundle:   $BUNDLE_ID (ad-hoc signed, verified)"
echo
echo "Next step to test:"
echo "  1. Open $DEST"
echo "  2. Say \"open accessibility settings\" (or open System Settings -> Privacy & Security -> Accessibility)"
echo "     and enable BurnOS once, then say \"check accessibility\"."
