#!/usr/bin/env bash
set -euo pipefail

# my_Remote macOS / Linux 一键启动脚本（需先编译: cargo build --release -p my-remote-app --features embedded-easytier）
# 用法示例 (MacBook Air 10.126.126.1):
#   sudo ./scripts/run_mesh_unix.sh --network <网络名> --secret <密钥> --ipv4 10.126.126.1/24 --lazy-p2p

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

if [[ -x "$ROOT_DIR/target/release/my-remote-app" ]]; then
  BIN="$ROOT_DIR/target/release/my-remote-app"
elif [[ -x "$ROOT_DIR/target/debug/my-remote-app" ]]; then
  BIN="$ROOT_DIR/target/debug/my-remote-app"
else
  echo "[错误] 未找到 my-remote-app，请先运行:"
  echo "  cargo build --release -p my-remote-app --features embedded-easytier"
  exit 1
fi

if [[ "$*" != *"--no-tun"* ]] && [[ "$(id -u)" -ne 0 ]]; then
  echo "[提示] 创建 macOS utun / Linux tun 虚拟网卡需要 sudo 权限（或加 --no-tun 跑无虚拟网卡模式）。"
  exit 1
fi

echo "[my_Remote] 启动自研内嵌加固版 EasyTier ($BIN)..."
exec "$BIN" mesh-up "$@"
