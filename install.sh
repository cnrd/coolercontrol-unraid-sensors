#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Installs the unraid-sensors CoolerControl plugin from a GitHub release
# (or from a local bundle file).
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/cnrd/coolercontrol-unraid-sensors/main/install.sh | sh
#   sh install.sh [--plugins-dir DIR] [--version X.Y.Z] [--target TARGET] [--bundle FILE]
#
# Options:
#   --plugins-dir DIR   CoolerControl plugins directory.
#                       Default: /etc/coolercontrol/plugins (native installs).
#                       CoolerControl in Docker on Unraid: point this at the
#                       container's config volume on the host, e.g.
#                       /mnt/user/appdata/coolercontrol/plugins
#   --version X.Y.Z     Release version to install (default: latest).
#   --target TARGET     Release architecture, e.g. x86_64 (auto-detected).
#   --bundle FILE       Install from a local release tarball instead of
#                       downloading (offline/air-gapped installs). If a
#                       matching FILE.sha256 exists, it is verified.
#
# The installer never overwrites an existing config.json and never touches
# running services: restart CoolerControl afterwards so it discovers the
# plugin.

set -eu

REPO="cnrd/coolercontrol-unraid-sensors"
PLUGIN_ID="unraid-sensors"
PLUGINS_DIR="/etc/coolercontrol/plugins"
VERSION=""
TARGET=""
BUNDLE=""

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: sh install.sh [--plugins-dir DIR] [--version X.Y.Z] [--target TARGET] [--bundle FILE]

Installs the unraid-sensors CoolerControl plugin from a GitHub release
or a local bundle tarball.

Options:
  --plugins-dir DIR   CoolerControl plugins directory.
                      Default: /etc/coolercontrol/plugins (native installs).
                      CoolerControl in Docker on Unraid: point this at the
                      container's config volume on the host, e.g.
                      /mnt/user/appdata/coolercontrol/plugins
  --version X.Y.Z     Release version to install (default: latest).
  --target TARGET     Release architecture (default: uname -m).
                      Currently available: x86_64.
  --bundle FILE       Install from a local release tarball instead of
                      downloading. A matching FILE.sha256 is verified when
                      present.
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --plugins-dir)
            PLUGINS_DIR="${2:?--plugins-dir requires a value}"
            shift 2
            ;;
        --version)
            VERSION="${2:?--version requires a value}"
            shift 2
            ;;
        --target)
            TARGET="${2:?--target requires a value}"
            shift 2
            ;;
        --bundle)
            BUNDLE="${2:?--bundle requires a value}"
            shift 2
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (see --help)"
            ;;
    esac
done

TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

verify_checksum() {
    # $1: tarball path, $2: checksum path (optional)
    tarball=$1
    checksum=$2
    [ -n "$checksum" ] && [ -f "$checksum" ] || return 0
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$(dirname "$tarball")" && sha256sum -c "$(basename "$checksum")" >/dev/null) ||
            die "checksum verification failed"
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$(dirname "$tarball")" && shasum -a 256 -c "$(basename "$checksum")" >/dev/null) ||
            die "checksum verification failed"
    else
        die "sha256sum or shasum is required to verify the bundle"
    fi
}

if [ -n "$BUNDLE" ]; then
    # Local bundle install (offline/air-gapped, or installer testing).
    [ -f "$BUNDLE" ] || die "bundle not found: $BUNDLE"
    TARBALL=$(basename "$BUNDLE")
    # Derive the version from the bundle name when not given explicitly.
    if [ -z "$VERSION" ]; then
        VERSION=$(echo "$TARBALL" | sed -n "s/^${PLUGIN_ID}-\([0-9][^\-]*\)-.*/\1/p")
    fi
    [ -n "$VERSION" ] || die "could not derive version from bundle name; pass --version"
    cp "$BUNDLE" "$TMP_DIR/$TARBALL"
    # Verify against a sidecar checksum when one exists.
    if [ -f "$BUNDLE.sha256" ]; then
        cp "$BUNDLE.sha256" "$TMP_DIR/"
        verify_checksum "$TMP_DIR/$TARBALL" "$TMP_DIR/$(basename "$BUNDLE.sha256")"
    fi
else
    command -v curl >/dev/null 2>&1 || die "curl is required"

    # Match the architecture suffix produced by make release-bundle.
    TARGET="${TARGET:-$(uname -m)}"
    [ "$TARGET" = x86_64 ] || die "unsupported architecture: $TARGET (available: x86_64)"

    # Resolve the latest release version when none was given.
    if [ -z "$VERSION" ]; then
        VERSION=$(
            curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" |
                sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -1
        )
        [ -n "$VERSION" ] || die "could not determine the latest release version"
        VERSION="${VERSION#v}"
    fi

    BASE_URL="https://github.com/$REPO/releases/download/v$VERSION"
    TARBALL="$PLUGIN_ID-$VERSION-$TARGET.tar.gz"

    echo "Downloading $PLUGIN_ID v$VERSION ($TARGET) ..."
    curl -fsSL -o "$TMP_DIR/$TARBALL" "$BASE_URL/$TARBALL" ||
        die "download failed — does release v$VERSION provide $TARGET?"
    curl -fsSL -o "$TMP_DIR/$TARBALL.sha256" "$BASE_URL/$TARBALL.sha256" ||
        die "could not download the checksum file"
    verify_checksum "$TMP_DIR/$TARBALL" "$TMP_DIR/$TARBALL.sha256"
fi

tar -xzf "$TMP_DIR/$TARBALL" -C "$TMP_DIR"
[ -d "$TMP_DIR/$PLUGIN_ID" ] || die "bundle does not contain a $PLUGIN_ID/ folder"
if grep -Eq '^manifest_version[[:space:]]*=[[:space:]]*2' "$TMP_DIR/$PLUGIN_ID/manifest.toml"; then
    die "catalog package: use CoolerControl to install it, or download the -x86_64.tar.gz manual bundle"
fi

# Install every packaged file. An existing user config.json is never
# touched; config-example.json is always refreshed as a reference. The plugin
# UI is a single self-contained index.html (v0.3.1+); the external app.js
# that v0.3.0 shipped is removed so upgrades do not leave it behind.
DEST_DIR="$PLUGINS_DIR/$PLUGIN_ID"
mkdir -p "$DEST_DIR/ui"
install -m 755 "$TMP_DIR/$PLUGIN_ID/$PLUGIN_ID" "$DEST_DIR/$PLUGIN_ID"
install -m 644 "$TMP_DIR/$PLUGIN_ID/manifest.toml" "$DEST_DIR/manifest.toml"
install -m 644 "$TMP_DIR/$PLUGIN_ID/config-example.json" "$DEST_DIR/config-example.json"
install -m 644 "$TMP_DIR/$PLUGIN_ID/ui/index.html" "$DEST_DIR/ui/index.html"
if [ -f "$DEST_DIR/ui/app.js" ]; then
    rm -f "$DEST_DIR/ui/app.js"
fi

# Verify the installed structure against the packaged release (P2-06).
missing=""
for required in \
    "$PLUGIN_ID" \
    "manifest.toml" \
    "config-example.json" \
    "ui/index.html"; do
    [ -f "$DEST_DIR/$required" ] || missing="$missing $required"
done
[ -z "$missing" ] || die "installed structure incomplete, missing:$missing"

# SELinux (native installs on Fedora and friends): the executable needs the
# bin_t label or systemd cannot run it (status=203/EXEC).
if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then
    labeled_path=$(readlink -f "$DEST_DIR/$PLUGIN_ID")
    echo "Labeling $labeled_path for SELinux"
    {
        semanage fcontext -a -t bin_t "$labeled_path" 2>/dev/null ||
            semanage fcontext -m -t bin_t "$labeled_path"
    }
    restorecon -v "$labeled_path"
fi

echo
echo "Installed $PLUGIN_ID v$VERSION into $DEST_DIR"
echo "  executable, manifest.toml, config-example.json, ui/index.html (self-contained)"
echo "  (an existing config.json, if any, was left untouched)"
echo
echo "Next steps:"
echo "  1. Restart CoolerControl so it discovers the plugin."
echo "  2. CoolerControl in Docker on Unraid:"
echo "     - the plugins directory must be the container's config volume"
echo "       (default template: /mnt/user/appdata/coolercontrol/plugins);"
echo "     - add a read-only path mapping /var/local/emhttp -> /var/local/emhttp"
echo "       to the container, then restart it."
echo "  3. Verify: CoolerControl -> Plugins shows '$PLUGIN_ID' running, and the"
echo "     'Unraid Storage' + 'Unraid State (synthetic)' devices appear."
