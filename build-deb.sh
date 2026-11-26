#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PKG_NAME="drive-workspace"
VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$PROJECT_DIR/Cargo.toml" | head -n 1)"
ARCH="$(dpkg --print-architecture)"

echo "正在构建 $PKG_NAME v$VERSION ($ARCH)…"
if [ -x /usr/bin/pkg-config ]; then
    PKG_CONFIG=/usr/bin/pkg-config cargo build --release --manifest-path "$PROJECT_DIR/Cargo.toml"
else
    cargo build --release --manifest-path "$PROJECT_DIR/Cargo.toml"
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -d -m 0755 \
    "$STAGE/DEBIAN" \
    "$STAGE/usr/bin" \
    "$STAGE/usr/share/applications" \
    "$STAGE/usr/share/icons/hicolor/scalable/apps"

install -m 0755 "$PROJECT_DIR/target/release/$PKG_NAME" "$STAGE/usr/bin/$PKG_NAME"
command -v strip >/dev/null 2>&1 && strip --strip-unneeded "$STAGE/usr/bin/$PKG_NAME" || true

cat > "$STAGE/usr/share/icons/hicolor/scalable/apps/$PKG_NAME.svg" <<'EOF'
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect x="6" y="6" width="116" height="116" rx="28" fill="#FFFFFF" stroke="#E0E4EA" stroke-width="3"/>
  <g transform="translate(18, 22) scale(0.92)">
    <path d="M35 10 L65 10 L96 64 L66 64 Z" fill="#FBBC04"/>
    <path d="M35 10 L50 36 L19 90 L4 64 Z" fill="#0F9D58"/>
    <path d="M19 90 L34 64 L96 64 L81 90 Z" fill="#4285F4"/>
    <path d="M66 64 L96 64 L81 90 L51 90 Z" fill="#1A73E8" opacity="0.22"/>
    <path d="M35 10 L50 36 L65 10 Z" fill="#EA4335" opacity="0.18"/>
  </g>
</svg>
EOF

cat > "$STAGE/usr/share/applications/$PKG_NAME.desktop" <<'EOF'
[Desktop Entry]
Type=Application
Name=Drive Workspace
GenericName=Google Drive Client
Comment=Browse, preview, upload and download Google Drive files
Exec=/usr/bin/drive-workspace
Icon=drive-workspace
Terminal=false
Categories=Network;FileTransfer;Utility;
StartupNotify=true
StartupWMClass=drive-workspace
EOF

INSTALLED_SIZE="$(du -sk "$STAGE/usr" | cut -f1)"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: $PKG_NAME
Version: $VERSION
Section: net
Priority: optional
Architecture: $ARCH
Installed-Size: $INSTALLED_SIZE
Maintainer: Drive Workspace Maintainers <noreply@github.com>
Homepage: https://github.com/xuhan-rgb/drive-workspace
Depends: libgtk-3-0, libglib2.0-0, libgdk-pixbuf-2.0-0 | libgdk-pixbuf2.0-0, libpango-1.0-0, libcairo2, ca-certificates
Recommends: gvfs-backends, gnome-online-accounts
Description: Native Linux desktop client for Google Drive
 Drive Workspace is a lightweight Rust/GTK 3 desktop client for Google Drive
 supporting fast cached browsing, concurrent uploads and downloads, clipboard
 copy/paste, built-in previews, and full Trash management.
EOF

cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database /usr/share/applications || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
EOF
chmod 0755 "$STAGE/DEBIAN/postinst"

cp "$STAGE/DEBIAN/postinst" "$STAGE/DEBIAN/postrm"
chmod 0755 "$STAGE/DEBIAN/postrm"

OUT_DIR="$PROJECT_DIR/dist"
mkdir -p "$OUT_DIR"
OUT_DEB="$OUT_DIR/${PKG_NAME}_${VERSION}_${ARCH}.deb"

dpkg-deb --build --root-owner-group "$STAGE" "$OUT_DEB"
echo "已生成安装包：$OUT_DEB"
