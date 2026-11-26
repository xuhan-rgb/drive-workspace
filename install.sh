#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

BIN_DIR="$HOME/.local/bin"
APP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"

mkdir -p "$BIN_DIR" "$APP_DIR" "$ICON_DIR"

echo "正在构建 Drive Workspace (release)…"
if [ -x /usr/bin/pkg-config ]; then
    PKG_CONFIG=/usr/bin/pkg-config cargo build --release --manifest-path "$PROJECT_DIR/Cargo.toml"
else
    cargo build --release --manifest-path "$PROJECT_DIR/Cargo.toml"
fi

install -m 0755 "$PROJECT_DIR/target/release/drive-workspace" "$BIN_DIR/drive-workspace"

cat > "$ICON_DIR/drive-workspace.svg" <<'EOF'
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

cat > "$APP_DIR/drive-workspace.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Drive Workspace
GenericName=Google Drive Client
Comment=Browse, preview, upload and download Google Drive files
Exec=$BIN_DIR/drive-workspace
Icon=drive-workspace
Terminal=false
Categories=Network;FileTransfer;Utility;
StartupNotify=true
StartupWMClass=drive-workspace
EOF

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$APP_DIR" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" >/dev/null 2>&1 || true

echo "已安装："
echo "  命令：$BIN_DIR/drive-workspace"
echo "  图标：$ICON_DIR/drive-workspace.svg"
echo "  桌面入口：$APP_DIR/drive-workspace.desktop"
