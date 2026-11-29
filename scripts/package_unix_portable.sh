#!/usr/bin/env bash
set -euo pipefail

# 跨平台 Unix 便携包打包脚本（供 macOS ARM64 / macOS x64 / Linux x64 本地或 GitHub Actions 复用）
# 用法：scripts/package_unix_portable.sh <bin_path> <archive_path>

if [ "$#" -lt 2 ]; then
  echo "Usage: $0 <binary-path> <output-tar-gz-path>" >&2
  exit 1
fi

BIN_PATH="$1"
OUT_ARCHIVE="$2"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [ ! -f "${BIN_PATH}" ]; then
  echo "[错误] 找不到已编译二进制: ${BIN_PATH}" >&2
  exit 1
fi

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

cp "${BIN_PATH}" "${STAGE_DIR}/my-remote-app"
chmod 0755 "${STAGE_DIR}/my-remote-app"

if [ -f "${REPO_ROOT}/scripts/run_mesh_unix.sh" ]; then
  cp "${REPO_ROOT}/scripts/run_mesh_unix.sh" "${STAGE_DIR}/run_mesh_unix.sh"
  chmod 0755 "${STAGE_DIR}/run_mesh_unix.sh"
fi

cat > "${STAGE_DIR}/README_DEPLOY.txt" <<'EOF'
my_Remote macOS / Linux 原生全功能便携版（原生 GPU 桌面端 + 自研加固 EasyTier P2P 组网 + 4:4:4 远程桌面）
====================================================================================================

【快速使用】
  1. 终端或直接双击运行 ./my-remote-app 启动图形界面（macOS 首次被控需在「系统设置 -> 隐私与安全性」授予屏幕录制与辅助功能权限）
  2. 如需内置 EasyTier 虚拟网卡自动组网，可使用 sudo ./my-remote-app 启动，或通过 ./run_mesh_unix.sh 单独拉起组网
  3. 在左侧「网络与安全设置」填入相同的私人网络名称与密钥并保存，即可看到所有在线 Win / Mac / Linux 设备一键直连
  4. 支持 GitHub Releases 自动检查更新、SHA-256 + Ed25519 验签与一键热替换重启
EOF

mkdir -p "$(dirname "${OUT_ARCHIVE}")"
COPYFILE_DISABLE=1 tar -C "${STAGE_DIR}" -czf "${OUT_ARCHIVE}" .

echo "[完成] Unix 便携包已生成: ${OUT_ARCHIVE}"
ls -lh "${OUT_ARCHIVE}"
