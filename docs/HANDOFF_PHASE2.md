# my_Remote Phase 1 → Phase 2 上下文交接文档

> **用途**：供新对话开局一次性读取，快速恢复项目全貌、本机开发约束与下一步开发目标。
> **当前时间节点**：Phase 1（自研加固版 P2P 组网 + QUIC 2K 4:4:4 传输原型）已全部实机验收通过，准备进入 **Phase 2（真实远程桌面采集、渲染与键鼠控制）**。

---

## 1. 项目定位与已锁定决策

- **目标**：开源跨平台远程桌面（**Windows / macOS / Linux 三端双向互控**），主打 **0 服务器成本开箱即用 P2P、抗代理 TUN / 多虚拟网卡干扰、2K/4K 4:4:4 写代码极致文字清晰度**。
- **开源协议**：**GNU AGPL-3.0**（兼容 EasyTier LGPL-3.0 与 RustDesk 底层 AGPL-3.0 模块）。
- **暂缓范围**：**Android 主控端推迟到 Phase 5**，当前聚焦 Win / macOS / Linux 桌面三端。
- **UI 方向**：完全抛弃 RustDesk Flutter UI，100% 自研 **UU 远程 × Parsec** 商业级界面（顶部一级扁平悬浮控制条 + 边缘吸附悬浮球 + `Alt+G` 迷你画中画 + 实时延迟/NAT/链路模式胶囊）。已确认的交互原型保存在 [docs/ui_prototype_v2.html](ui_prototype_v2.html)。
- **网络运行模式（已确认的产品需求）**：
  - **默认模式（按需远控）**：平时主控端不建虚拟网卡/不主动打洞，被控端仅保活 1 条极轻量信令连接（开启 `lazy_p2p = true`，空闲 0 端口扫射），**仅在发起远程连接时才定向对目标设备秒级打洞**；
  - **手动模式（常驻组网开关）**：当用户手动打开 UI 里的组网开关时，才拉起 Wintun/utun 虚拟网卡（替代 `easytier-gui`，便于 SSH/局域网访问）。

---

## 2. 当前仓库结构（`d:\my_Remote`）

- `Cargo.toml`：5-crate Rust Workspace（`exclude = ["vendor/easytier"]`）
  - `crates/my-remote-proto`：协议帧定义（`PlatformOs` / `NatType` / `LinkMode` / `ColorMode` / `DirtyRect` / `KeymapProfile` / `InputEvent` / `VideoFramePacket` 等）
  - `crates/my-remote-net`：
    - `nic_filter.rs`（跨平台物理出口识别，过滤 Clash/VPN/Hyper-V/APIPA）
    - `doh.rs`（阿里 DoH 直连解析，反 198.18 Fake-IP）
    - `stun_probe.rs`（`IP_UNICAST_IF` / `IP_BOUND_IF` / `SO_BINDTODEVICE` 绕过代理直测真实 NAT 与步长）
    - `bootstrap_pool.rs`（引导节点并发测速与坏节点剔除）
    - `quic_transport.rs`（`quinn` 多流传输：Stream 0 控制/RTT、Stream 1 高优键鼠、Stream 2 视频；已将 MTU 锁在 `initial=1280 / upper=1340` 完美适配 EasyTier TUN `mtu=1380`，消灭 `WSAEMSGSIZE 10040`）
    - `mesh.rs`（`--features embedded-easytier` 源码级内嵌 `vendor/easytier`，支持 `--lazy-p2p`、`pub_ips` 遥测）
  - `crates/my-remote-media`：64×64 脏瓦片差分 + 可逆 G-Delta 4:4:4 平面变换 + Zstd 无损编解码器（`Tile444Encoder` / `Tile444Decoder`）+ 现有 `SyntheticCodeCapturer`（Phase 2 将在此新增真实 DXGI / ScreenCaptureKit / PipeWire 采集器）
  - `crates/my-remote-input`：`CoderKeymapTranslator`（含 `MacToWinLinuxCoder`，`Cmd+C/V` 映射且保留终端 `Ctrl+C`）+ 现有 `DryRunInjector`（Phase 2 将在此新增真实键鼠注入器）
  - `crates/my-remote-app`：CLI 入口（`doctor` / `host` / `connect` / `mesh-up`）+ `build.rs`（Windows 自动拷贝 `wintun.dll` 与 `Packet.dll`）
- `vendor/easytier`：源码级 Fork 的 **EasyTier v2.6.4**，已打 **9 项补丁**，详见 [docs/EASYTIER_PATCHES.md](EASYTIER_PATCHES.md)
- `docs/ARCHITECTURE.md`：总体架构与里程碑
- `scripts/`：
  - `run_mesh.ps1`（本机 Windows 启动脚本，优先使用 `target/release/my-remote-app.exe`，支持 `-LazyP2p`）
  - `package_win_portable.ps1`（生成 `dist/my-remote-win-x64` 与 11.7 MB 便携 zip）
  - `run_mesh_unix.sh`（macOS / Linux 启动脚本）

---

## 3. Phase 1 实机验收成果

测试环境三台真实设备（已完全摆脱官方 `easytier-gui`）：
- `.1` (`10.126.126.1`)：`macbook-air`（macOS）
- `.2` (`10.126.126.2`)：`DESKTOP-IACSVQ9`（本开发机，Windows 11，企业低端口对称 NAT + Clash Verge Rev TUN + 深信服 SSL VPN + 上级网关海外透明代理）
- `.3` (`10.126.126.3`)：`CHINAMI-9UTFHL8`（Windows，上海电信 `PortRestricted` Cone）

实测成绩：
- **三机三角全 P2P 直连**：`.2 ↔ .3` **`4 ~ 6 ms`（秒穿，0 丢包）**、`.2 ↔ .1` **`4 ~ 5 ms`**、`.1 ↔ .3` **`6 ~ 9 ms`**；
- **零干扰**：Clash TUN 非 DoH 泄露 **0 条**、深信服 VPN 混入 **0 个**、APIPA/Fake-IP **0 个**、`pub_ips` 仅保留真实国内 IP；
- **按需打洞**：`-LazyP2p` 空闲/打洞后仅占 5~8 个 UDP 套接字（物理网卡 1~3 个）；
- **真实跨机 `.2 ↔ .3` 2K 4:4:4 QUIC 压测**：QUIC 握手 **`10.9 ms`**，应用层控制流 RTT **`4.52 ms`**，2K 4:4:4 无损关键帧 **`138.5 KB`**，90 帧平均码率 **`0.48 Mbps`**。

---

## 4. 本机 Windows 开发环境关键约束（务必遵守！）

1. **磁盘与工具链路径（C 盘空间紧张，工具链装在 D 盘）**：
   每次新建 PowerShell 编译命令必须注入以下环境变量：
   ```powershell
   $env:RUSTUP_HOME = "D:\.rustup"
   $env:CARGO_HOME = "D:\.cargo"
   $protocDir = "C:\Users\Mayn\AppData\Local\Microsoft\WinGet\Packages\Google.Protobuf_Microsoft.Winget.Source_8wekyb3d8bbwe\bin"
   $env:PROTOC = "$protocDir\protoc.exe"
   $dllDir = "d:\my_Remote\vendor\easytier\easytier\third_party\x86_64"
   $env:Path = "D:\.cargo\bin;C:\Program Files\Git\cmd;$protocDir;$dllDir;$env:Path"
   ```
   已装好 Rust/Cargo (`stable-x86_64-pc-windows-msvc`)、VS Build Tools 2026 + Windows 11 SDK `10.0.26100.0`、`protoc`、`Git`。
2. **内存保护**：本机 31 GB 内存但日常可用约 5~7 GB，编译带 `--features embedded-easytier` 时**务必加 `-j 3` 或 `-j 4`**（不加并发限制会导致 `rustc` OOM `0xc0000409`）。
3. **绝对不要杀 Clash Verge**：本机联网依赖 Clash Verge Rev，严禁强杀 `clash-verge` / `verge-mihomo`。
4. **注意运行中的 `my-remote-app.exe` 文件锁**：用户日常可能一直在管理员 PowerShell 里跑着 `target\release\my-remote-app.exe` 维持组网；如需重编覆盖，先在同盘符将其 `Move-Item` 重命名为 `my-remote-app.running*.exe` 再链接（NTFS 原子换包，不中断用户当前组网）。
5. **Wintun 权限边界**：创建 Wintun 虚拟网卡需管理员权限（由用户在管理员 PowerShell 启动）；`doctor` / `host` / `connect` / `--no-tun` 均无需管理员权限，AI 可直接运行测试。
6. **保密**：绝不将用户的真实组网密钥或代理配置写入仓库文件。

---

## 5. 下一步任务：Phase 2（真实远程桌面串流引擎）

推荐推进顺序：
1. **Step 2.1 — Windows 真实抓屏（DXGI Desktop Duplication）**：
   - 在 `crates/my-remote-media` 新增 `DxgiCapturer`（实现 `ScreenCapturer` Trait，利用 DXGI 原生脏矩形与帧事件驱动，彻底摆脱 Windows 15.6ms `sleep` 限制，静止 0 帧 0 带宽，动时贴满高刷）；
   - 保持跨平台 Trait 边界，后续平滑接入 macOS `ScreenCaptureKit` 与 Linux `PipeWire/DRM`。
2. **Step 2.2 — 原生 1:1 HiDPI 查看窗口（`winit` + `wgpu`）**：
   - 在 `crates/my-remote-app` 实现实时解码渲染窗口，点对点 1:1 物理像素渲染 2K/4K 4:4:4 画面（文字零模糊），附带实时 RTT / FPS / 码率 / 链路状态标题栏或 HUD。
3. **Step 2.3 — 真实键鼠控制与剪贴板**：
   - 在 `crates/my-remote-input` 实现 Windows 原生 `SendInput` 注入器（接入现有 `CoderKeymapTranslator`，支持鼠标绝对坐标映射、滚轮、组合快捷键），随后补齐 macOS / Linux 注入与双向剪贴板同步。
   - **重要**：在 `.2 ↔ .3` 上实机体验真实高清 4:4:4 远程写代码与操控！
4. **Step 2.4 — UU 远程风格桌面外壳与三端构建**：
   - 按 [docs/ui_prototype_v2.html](ui_prototype_v2.html) 落地桌面 UI（设备列表、默认按需打洞 vs 手动常驻组网开关、顶部悬浮控制条/悬浮球），并编译部署到 `.1`（macOS）与 Linux。
