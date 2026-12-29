#!/usr/bin/env bash
# Build the Carbonis Linux desktop package (AppImage).
#
# One command, from a clean checkout:
#
#     scripts/package-linux.sh
#
# It builds the release client, assembles an AppDir with the menu entry and
# icon, bundles the shared libraries the client needs, and produces
# dist/Carbonis-<arch>.AppImage. The downloaded packaging tools are cached in
# target/package-tools, so re-runs are fast.
#
# Requirements: cargo, curl, and a C toolchain (the client's build scripts
# need it). No FUSE needed: the tool AppImages are extracted and run in place.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

APP_NAME="Carbonis"
DESKTOP_NAME="carbonis"
BIN="carbonis-client"
ARCH="$(uname -m)"
DIST_DIR="$ROOT/dist"
TOOLS_DIR="$ROOT/target/package-tools"
APPDIR="$ROOT/target/appdir"
OUT="$DIST_DIR/${APP_NAME}-${ARCH}.AppImage"

for tool in cargo curl; do
    command -v "$tool" >/dev/null || { echo "error: $tool is required" >&2; exit 1; }
done

echo "==> Building release client"
cargo build --release -p carbonis-client

echo "==> Assembling AppDir"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin"
cp "target/release/$BIN" "$APPDIR/usr/bin/"

# Menu icon in the freedesktop hicolor sizes.
for size in 16 24 32 48 64 128 256 512; do
    mkdir -p "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps"
    cp "client/icons/${DESKTOP_NAME}-${size}.png" \
        "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps/${DESKTOP_NAME}.png"
done
cp "client/icons/${DESKTOP_NAME}.svg" "$APPDIR/${DESKTOP_NAME}.svg"

# Desktop menu entry: name and icon shown by the desktop environment.
cat > "$APPDIR/${DESKTOP_NAME}.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=${APP_NAME}
Comment=Self-hosted team chat
Exec=${BIN}
Icon=${DESKTOP_NAME}
Terminal=false
Categories=Network;InstantMessaging;Chat;
EOF

# AppImage launcher.
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/carbonis-client" "$@"
EOF
chmod +x "$APPDIR/AppRun"

echo "==> Fetching packaging tools (cached in target/package-tools)"
mkdir -p "$TOOLS_DIR"
LDEPLOY_APPIMAGE="$TOOLS_DIR/linuxdeploy-x86_64.AppImage"
ATOOL_APPIMAGE="$TOOLS_DIR/appimagetool-x86_64.AppImage"
if [ ! -x "$LDEPLOY_APPIMAGE" ]; then
    curl -fL --retry 3 -o "$LDEPLOY_APPIMAGE" \
        https://github.com/linuxdeploy/linuxdeploy/releases/latest/download/linuxdeploy-x86_64.AppImage
fi
if [ ! -x "$ATOOL_APPIMAGE" ]; then
    curl -fL --retry 3 -o "$ATOOL_APPIMAGE" \
        https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
fi
chmod +x "$LDEPLOY_APPIMAGE" "$ATOOL_APPIMAGE"

# Extract the tool AppImages so no FUSE is needed.
LDEPLOY_ROOT="$TOOLS_DIR/linuxdeploy-root"
ATOOL_ROOT="$TOOLS_DIR/appimagetool-root"
if [ ! -x "$LDEPLOY_ROOT/squashfs-root/AppRun" ]; then
    mkdir -p "$LDEPLOY_ROOT"
    (cd "$LDEPLOY_ROOT" && "$LDEPLOY_APPIMAGE" --appimage-extract >/dev/null)
fi
if [ ! -x "$ATOOL_ROOT/squashfs-root/AppRun" ]; then
    mkdir -p "$ATOOL_ROOT"
    (cd "$ATOOL_ROOT" && "$ATOOL_APPIMAGE" --appimage-extract >/dev/null)
fi

echo "==> Bundling libraries into the AppDir"
"$LDEPLOY_ROOT/squashfs-root/AppRun" --appdir "$APPDIR"

echo "==> Building AppImage"
mkdir -p "$DIST_DIR"
rm -f "$OUT"
ARCH="$ARCH" "$ATOOL_ROOT/squashfs-root/AppRun" "$APPDIR" "$OUT"

echo "==> Done: $OUT"