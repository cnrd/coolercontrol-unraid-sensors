#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Installs the unraid-sensors CoolerControl plugin from a GitHub release.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/cnrd/coolercontrol-unraid-sensors/main/install.sh | sh
#   sh install.sh [--plugins-dir DIR] [--version X.Y.Z] [--target TARGET]
#
# Options:
#   --plugins-dir DIR   CoolerControl plugins directory.
#                       Default: /etc/coolercontrol/plugins (native installs).
#                       CoolerControl in Docker on Unraid: point this at the
#                       container's config volume on the host, e.g.
#                       /mnt/user/appdata/coolercontrol/plugins
#   --version X.Y.Z     Release version to install (default: latest).
#   --target TARGET     Build target, e.g. x86_64-unknown-linux-musl
#                       (default: auto-detected static musl target).
#
# The installer never touches running services: restart CoolerControl
# afterwards so it discovers the plugin.

set -eu

REPO="cnrd/coolercontrol-unraid-sensors"
PLUGIN_ID="unraid-sensors"
PLUGINS_DIR="/etc/coolercontrol/plugins"
VERSION=""
TARGET=""

die() {
    echo "error: $*" >&2
    exit 1
}

usage() {
    cat <<'EOF'
Usage: sh install.sh [--plugins-dir DIR] [--version X.Y.Z] [--target TARGET]

Installs the unraid-sensors CoolerControl plugin from a GitHub release.

Options:
  --plugins-dir DIR   CoolerControl plugins directory.
                      Default: /etc/coolercontrol/plugins (native installs).
                      CoolerControl in Docker on Unraid: point this at the
                      container's config volume on the host, e.g.
                      /mnt/user/appdata/coolercontrol/plugins
  --version X.Y.Z     Release version to install (default: latest).
  --target TARGET     Build target, e.g. x86_64-unknown-linux-musl
                      (default: auto-detected static musl target).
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
        -h | --help)
            usage
            exit 0
            ;;
        *)
            die "unknown argument: $1 (see --help)"
            ;;
    esac
done

command -v curl >/dev/null 2>&1 || die "curl is required"

# Auto-detect the static musl target for this architecture.
case "$(uname -m)" in
    x86_64) DEFAULT_TARGET="x86_64-unknown-linux-musl" ;;
    aarch64 | arm64) DEFAULT_TARGET="aarch64-unknown-linux-musl" ;;
    *) die "unsupported architecture: $(uname -m)" ;;
esac
TARGET="${TARGET:-$DEFAULT_TARGET}"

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

TMP_DIR=$(mktemp -d)
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

echo "Downloading $PLUGIN_ID v$VERSION ($TARGET) ..."
curl -fsSL -o "$TMP_DIR/$TARBALL" "$BASE_URL/$TARBALL" ||
    die "download failed — does release v$VERSION provide $TARGET?"
curl -fsSL -o "$TMP_DIR/$TARBALL.sha256" "$BASE_URL/$TARBALL.sha256" ||
    die "could not download the checksum file"

# Verify the download before installing anything.
if command -v sha256sum >/dev/null 2>&1; then
    (cd "$TMP_DIR" && sha256sum -c "$TARBALL.sha256" >/dev/null) ||
        die "checksum verification failed"
elif command -v shasum >/dev/null 2>&1; then
    (cd "$TMP_DIR" && shasum -a 256 -c "$TARBALL.sha256" >/dev/null) ||
        die "checksum verification failed"
else
    echo "warning: no sha256 tool found; skipping checksum verification" >&2
fi

tar -xzf "$TMP_DIR/$TARBALL" -C "$TMP_DIR"

DEST_DIR="$PLUGINS_DIR/$PLUGIN_ID"
mkdir -p "$DEST_DIR"
install -m 755 "$TMP_DIR/$PLUGIN_ID/$PLUGIN_ID" "$DEST_DIR/$PLUGIN_ID"
install -m 644 "$TMP_DIR/$PLUGIN_ID/manifest.toml" "$DEST_DIR/manifest.toml"
# Never overwrite an existing user config; ship the example alongside it.
if [ ! -f "$DEST_DIR/config.json" ]; then
    install -m 644 "$TMP_DIR/$PLUGIN_ID/config-example.json" \
        "$DEST_DIR/config-example.json"
fi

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
echo
echo "Next steps:"
echo "  1. Restart CoolerControl so it discovers the plugin."
echo "  2. CoolerControl in Docker on Unraid:"
echo "     - the plugins directory must be the container's config volume"
echo "       (default template: /mnt/user/appdata/coolercontrol/plugins);"
echo "     - add a read-only path mapping /var/local/emhttp -> /var/local/emhttp"
echo "       to the container, then restart it."
echo "  3. Verify: CoolerControl -> Plugins shows '$PLUGIN_ID' running, and the"
echo "     'Unraid Storage' + 'Unraid Storage Virtual' devices appear."