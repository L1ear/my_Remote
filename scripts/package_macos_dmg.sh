#!/usr/bin/env bash
set -euo pipefail

# 生成标准 macOS .app Bundle 与拖拽安装 .dmg 镜像
# 用法：scripts/package_macos_dmg.sh <binary-path> <version> <output-dmg-path>

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <binary-path> <version> <output-dmg-path>" >&2
  exit 1
fi

BIN_PATH="$1"
VERSION="$2"
OUT_DMG="$3"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ICON_PNG="${REPO_ROOT}/assets/icon.png"

if [ ! -f "${BIN_PATH}" ]; then
  echo "[错误] 找不到已编译二进制: ${BIN_PATH}" >&2
  exit 1
fi

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

APP_DIR="${STAGE_DIR}/my_Remote.app"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources"

cp "${BIN_PATH}" "${APP_DIR}/Contents/MacOS/my-remote-app"
chmod 0755 "${APP_DIR}/Contents/MacOS/my-remote-app"

# 使用 macOS 原生 sips + iconutil 从 512px PNG 生成多分辨率 AppIcon.icns
if [ -f "${ICON_PNG}" ] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ICONSET="${STAGE_DIR}/AppIcon.iconset"
  mkdir -p "${ICONSET}"
  for sz in 16 32 128 256 512; do
    sips -z "${sz}" "${sz}" "${ICON_PNG}" --out "${ICONSET}/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    if [ "${sz2}" -le 512 ]; then
      sips -z "${sz2}" "${sz2}" "${ICON_PNG}" --out "${ICONSET}/icon_${sz}x${sz}@2x.png" >/dev/null
    fi
  done
  iconutil -c icns "${ICONSET}" -o "${APP_DIR}/Contents/Resources/AppIcon.icns"
  rm -rf "${ICONSET}"
fi

cat > "${APP_DIR}/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>my_Remote</string>
    <key>CFBundleDisplayName</key>
    <string>my_Remote</string>
    <key>CFBundleIdentifier</key>
    <string>io.github.l1ear.my-remote</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>my-remote-app</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSScreenCaptureUsageDescription</key>
    <string>my_Remote 需要屏幕录制权限以便作为被控端共享您的桌面画面。</string>
    <key>NSAccessibilityUsageDescription</key>
    <string>my_Remote 需要辅助功能权限以便接收远端键盘与鼠标控制操作。</string>
</dict>
</plist>
EOF

# Ad-hoc 签名确保 Apple Silicon 正常运行且 macOS TCC 权限记忆稳定
if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "${APP_DIR}"
fi

# 放入 Applications 软链接，方便拖拽安装
DMG_ROOT="${STAGE_DIR}/dmg-root"
mkdir -p "${DMG_ROOT}"
cp -R "${APP_DIR}" "${DMG_ROOT}/my_Remote.app"
ln -s /Applications "${DMG_ROOT}/Applications"

mkdir -p "$(dirname "${OUT_DMG}")"
rm -f "${OUT_DMG}"
hdiutil create \
  -volname "my_Remote ${VERSION}" \
  -srcfolder "${DMG_ROOT}" \
  -ov \
  -format UDZO \
  "${OUT_DMG}"

echo "[完成] macOS DMG 安装包已生成: ${OUT_DMG}"
ls -lh "${OUT_DMG}"
