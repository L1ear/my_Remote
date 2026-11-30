#!/usr/bin/env bash
set -euo pipefail

# 生成标准 macOS .pkg 安装包：
# 1. 安装 /Applications/my_Remote.app（含多分辨率 AppIcon.icns 与 ad-hoc 签名）
# 2. 自动安装并启动 root LaunchDaemon (io.github.l1ear.my-remote.daemon) 负责 EasyTier + utun 虚拟网卡
# 3. 桌面 App 保持当前普通用户运行，完整保留屏幕录制/辅助功能 TCC 权限、剪贴板与托盘体验
#
# 用法：scripts/package_macos_pkg.sh <binary-path> <version> <output-pkg-path>

if [ "$#" -lt 3 ]; then
  echo "Usage: $0 <binary-path> <version> <output-pkg-path>" >&2
  exit 1
fi

BIN_PATH="$1"
VERSION="$2"
OUT_PKG="$3"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
ICON_PNG="${REPO_ROOT}/assets/icon.png"

if [ ! -f "${BIN_PATH}" ]; then
  echo "[错误] 找不到已编译二进制: ${BIN_PATH}" >&2
  exit 1
fi

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

PAYLOAD_ROOT="${STAGE_DIR}/payload"
SCRIPTS_DIR="${STAGE_DIR}/scripts"
APP_DIR="${PAYLOAD_ROOT}/Applications/my_Remote.app"
mkdir -p "${APP_DIR}/Contents/MacOS" "${APP_DIR}/Contents/Resources" "${SCRIPTS_DIR}"

cp "${BIN_PATH}" "${APP_DIR}/Contents/MacOS/my-remote-app"
chmod 0755 "${APP_DIR}/Contents/MacOS/my-remote-app"

# 从 512px PNG 生成多分辨率 AppIcon.icns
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
    <string>Lucidesk 澄屏</string>
    <key>CFBundleDisplayName</key>
    <string>Lucidesk 澄屏</string>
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
    <string>Lucidesk 澄屏需要屏幕录制权限以便作为被控端共享您的桌面画面。</string>
    <key>NSAccessibilityUsageDescription</key>
    <string>Lucidesk 澄屏需要辅助功能权限以便接收远端键盘与鼠标控制操作。</string>
</dict>
</plist>
EOF

# Ad-hoc 签名确保 Apple Silicon 正常运行且 TCC 权限记忆稳定
if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "${APP_DIR}"
fi

# preinstall：覆盖升级前优雅停止旧守护进程并退出旧客户端
cat > "${SCRIPTS_DIR}/preinstall" <<'EOF'
#!/bin/bash
set -u
/bin/launchctl bootout system/io.github.l1ear.my-remote.daemon >/dev/null 2>&1 || true
/usr/bin/pkill -x my-remote-app >/dev/null 2>&1 || true
sleep 0.4
exit 0
EOF
chmod 0755 "${SCRIPTS_DIR}/preinstall"

# postinstall：使用本机持久代码签名证书签名 .app（保留屏幕录制/辅助功能 TCC 授权），随后注册并启动 LaunchDaemon
cat > "${SCRIPTS_DIR}/postinstall" <<'EOF'
#!/bin/bash
set -u
APP="/Applications/my_Remote.app"
BIN="${APP}/Contents/MacOS/my-remote-app"
if [ ! -x "${BIN}" ]; then
  exit 0
fi

# 拷贝一份临时签名助手到独立路径执行 sign-macos-bundle，避免在 Apple Silicon 上直接改写正在运行自身的二进制签名段触发内核 CS_KILL；
# 仅在首次从旧版 ad-hoc 迁移时清理一次失效 cdhash，此后无论自动更新还是覆盖安装新版 .pkg，屏幕录制与辅助功能授权均 100% 持久保留！
SIGN_TMP_DIR="$(mktemp -d)"
SIGN_HELPER="${SIGN_TMP_DIR}/my-remote-signer"
if cp "${BIN}" "${SIGN_HELPER}" 2>/dev/null; then
  chmod 0755 "${SIGN_HELPER}"
  /usr/bin/codesign --force --sign - "${SIGN_HELPER}" >/dev/null 2>&1 || true
  "${SIGN_HELPER}" sign-macos-bundle --bundle "${APP}" || true
fi
rm -rf "${SIGN_TMP_DIR}"

CONSOLE_USER="$(/usr/bin/stat -f %Su /dev/console 2>/dev/null || true)"
USER_CFG=""
if [ -n "${CONSOLE_USER}" ] && [ "${CONSOLE_USER}" != "root" ] && [ "${CONSOLE_USER}" != "loginwindow" ]; then
  USER_HOME="$(/usr/bin/dscl . -read "/Users/${CONSOLE_USER}" NFSHomeDirectory 2>/dev/null | awk '{print $2}' || true)"
  if [ -n "${USER_HOME}" ] && [ -f "${USER_HOME}/Library/Application Support/my_Remote/config.json" ]; then
    USER_CFG="${USER_HOME}/Library/Application Support/my_Remote/config.json"
  fi
fi

if [ -n "${USER_CFG}" ]; then
  "${BIN}" install-service --from-config "${USER_CFG}" || true
else
  "${BIN}" install-service || true
fi
exit 0
EOF
chmod 0755 "${SCRIPTS_DIR}/postinstall"

COMPONENT_PKG="${STAGE_DIR}/my_remote_component.pkg"
pkgbuild \
  --root "${PAYLOAD_ROOT}" \
  --scripts "${SCRIPTS_DIR}" \
  --identifier "io.github.l1ear.my-remote.pkg" \
  --version "${VERSION}" \
  --install-location "/" \
  "${COMPONENT_PKG}"

mkdir -p "$(dirname "${OUT_PKG}")"
rm -f "${OUT_PKG}"
productbuild \
  --package "${COMPONENT_PKG}" \
  "${OUT_PKG}"

echo "[完成] macOS PKG 安装包已生成（含 LaunchDaemon 系统服务）: ${OUT_PKG}"
ls -lh "${OUT_PKG}"
