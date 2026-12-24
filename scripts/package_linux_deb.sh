#!/usr/bin/env bash
set -euo pipefail

# 生成标准 Linux Debian/Ubuntu .deb 安装包（含桌面快捷方式与应用图标）
# 用法：scripts/package_linux_deb.sh <binary-path> <version> <output-deb-path>

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <binary-path> <version> <output-deb-path>" >&2
  exit 1
fi

BIN_PATH="$1"
VERSION="$2"
OUT_DEB="$3"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ICON_PNG="${REPO_ROOT}/assets/icon.png"

if [ ! -f "${BIN_PATH}" ]; then
  echo "[错误] 找不到已编译二进制: ${BIN_PATH}" >&2
  exit 1
fi

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

PKG_DIR="${STAGE_DIR}/pkg"
mkdir -p \
  "${PKG_DIR}/DEBIAN" \
  "${PKG_DIR}/usr/bin" \
  "${PKG_DIR}/usr/share/applications" \
  "${PKG_DIR}/usr/share/icons/hicolor/512x512/apps"
chmod 0755 "${PKG_DIR}/DEBIAN"

cp "${BIN_PATH}" "${PKG_DIR}/usr/bin/my-remote-app"
chmod 0755 "${PKG_DIR}/usr/bin/my-remote-app"

if pkg-config --exists libpipewire-0.3; then
  cc -O2 -Wall -Werror=implicit-function-declaration \
    "${REPO_ROOT}/crates/my-remote-app/src/host_session/portal_pw.c" \
    $(pkg-config --cflags --libs libpipewire-0.3) -o "${PKG_DIR}/usr/bin/lucidesk-pw"
fi

if [ -f "${ICON_PNG}" ]; then
  cp "${ICON_PNG}" "${PKG_DIR}/usr/share/icons/hicolor/512x512/apps/my-remote.png"
  chmod 0644 "${PKG_DIR}/usr/share/icons/hicolor/512x512/apps/my-remote.png"
fi

cat > "${PKG_DIR}/usr/share/applications/my-remote.desktop" <<'EOF'
[Desktop Entry]
Name=my_Remote
Comment=Cross-Platform 4:4:4 P2P Remote Desktop
Exec=/usr/bin/my-remote-app
Icon=my-remote
Terminal=false
Type=Application
Categories=Network;RemoteAccess;Utility;
StartupNotify=true
EOF
chmod 0644 "${PKG_DIR}/usr/share/applications/my-remote.desktop"

cat > "${PKG_DIR}/DEBIAN/control" <<EOF
Package: my-remote
Version: ${VERSION}
Section: net
Priority: optional
Architecture: amd64
Depends: libwebkit2gtk-4.1-0, libgtk-3-0t64 | libgtk-3-0, libxkbcommon-x11-0, libxtst6, pulseaudio-utils,
 python3, python3-dbus, python3-gi, gir1.2-gstreamer-1.0, gstreamer1.0-pipewire, gstreamer1.0-plugins-base
Maintainer: my_Remote Contributors <noreply@github.com>
Description: Cross-platform 4:4:4 P2P remote desktop
 High-reliability P2P mesh remote desktop powered by hardened EasyTier
 and 4:4:4 lossless text sharpness rendering with systemd mesh daemon.
EOF
chmod 0644 "${PKG_DIR}/DEBIAN/control"

cat > "${PKG_DIR}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    /usr/bin/my-remote-app install-service || true
  fi
fi
exit 0
EOF
chmod 0755 "${PKG_DIR}/DEBIAN/postinst"

cat > "${PKG_DIR}/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
  if command -v systemctl >/dev/null 2>&1 && [ -d /run/systemd/system ]; then
    /usr/bin/my-remote-app uninstall-service || true
  fi
fi
exit 0
EOF
chmod 0755 "${PKG_DIR}/DEBIAN/prerm"

mkdir -p "$(dirname "${OUT_DEB}")"
rm -f "${OUT_DEB}"
dpkg-deb --root-owner-group --build "${PKG_DIR}" "${OUT_DEB}"

echo "[完成] Linux DEB 安装包已生成: ${OUT_DEB}"
ls -lh "${OUT_DEB}"
