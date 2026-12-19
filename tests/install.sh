#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Run from the repository root with the x86_64 bundle made by make release-bundle.
set -eu

bundle=${1:?expected a release bundle}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export RELEASE_DIR="$tmp/release" RELEASE_VERSION="$version"
mkdir "$RELEASE_DIR" "$tmp/bin"
cp "$bundle" "$bundle.sha256" "$RELEASE_DIR/"

# Serve just the latest-release metadata and the two files produced by Make.
cat > "$tmp/bin/curl" <<'EOF'
#!/bin/sh
set -eu
repo=cnrd/coolercontrol-unraid-sensors
base="https://github.com/$repo/releases/download/v$RELEASE_VERSION"
[ "$1" = -fsSL ]
if [ "$2" = "https://api.github.com/repos/$repo/releases/latest" ]; then
    printf '{"tag_name":"v%s"}\n' "$RELEASE_VERSION"
else
    [ "$2" = -o ]
    [ "$4" = "$base/${4##*/}" ]
    cp "$RELEASE_DIR/${4##*/}" "$3"
fi
EOF
chmod +x "$tmp/bin/curl"
export PATH="$tmp/bin:$PATH"

plugin="$tmp/plugins/unraid-sensors"
sh install.sh --plugins-dir "$tmp/plugins"
test -x "$plugin/unraid-sensors"
grep -Fx "version = \"$version\"" "$plugin/manifest.toml"
echo '{}' > "$plugin/config.json"
sh install.sh --plugins-dir "$tmp/plugins" --version "$version" --target x86_64
grep -Fx '{}' "$plugin/config.json"

if sh install.sh --plugins-dir "$tmp/plugins" --bundle "${bundle%.tar.gz}-musl.tar.gz" 2>"$tmp/error"; then
    echo "Manual installer accepted a managed package" >&2
    exit 1
fi
grep -F 'catalog package' "$tmp/error"

echo corrupt >> "$RELEASE_DIR/$(basename "$bundle")"
if sh install.sh --plugins-dir "$tmp/plugins" 2>"$tmp/error"; then
    echo "Installer accepted a corrupt release" >&2
    exit 1
fi
grep -F 'checksum verification failed' "$tmp/error"
