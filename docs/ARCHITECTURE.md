# my_Remote 架构设计与分阶段开发路线图

> **定位**：一款面向开发者与多平台日常办公的开源远程桌面软件（Windows / macOS / Linux 三端双向互控），主打 **零服务器成本开箱即用 P2P、抗代理/多网卡干扰、以及 2K/4K 4:4:4 极致文字清晰度**。
>
> **开源协议**：**GNU AGPL-3.0**（兼容 EasyTier LGPL-3.0 与 RustDesk 底层 AGPL-3.0 模块）。

---

## 一、核心设计原则（针对真实痛点）

1. **三端对等单程序（Peer-to-Peer Agent）**：Windows / macOS / Linux 运行同一套架构，每台设备同时具备 **Host（被控）** 与 **Viewer（主控）** 能力。
2. **组网优先、彻底告别“玄学打洞”**：
   - 基于 **EasyTier** 成熟的多策略打洞引擎（Cone / Sym-to-Cone / 端口预测 / 生日攻击 / Mesh 多跳），通过**源码级物理出口绑定 + 内置 DoH 反 Fake-IP**，彻底免疫 Clash/Mihomo TUN、公司 SSL VPN、WSL/Docker 虚拟网卡对 STUN 与打洞的干扰；
   - **0 服务器成本开箱即用**：内置引导节点池健康探测与优选（自动剔除超时/拒连坏节点），同时预留私有节点与免费 Serverless 信令（如 Cloudflare Workers）扩展位；
   - **全链路透明可观测**：UI 顶部常驻链路胶囊，实时展示 `P2P直连 / Mesh跳板 / 中继`、双端 NAT 类型、实时 RTT/丢包、以及代理 TUN 冲突一键诊断。
3. **专为“写代码/办公 4:4:4”优化，而非照搬游戏串流**：
   - 画面 90% 时间静止或局部变动，采用 **VFR（按需刷新 0~60fps）+ 脏矩形（Dirty Rects）+ 停帧无损锐化（Build-to-Lossless）**；
   - 绕开 AMD / 早期 Apple Silicon（M1/M2）缺少 H.265 4:4:4 硬编的硬件碎片化陷阱：**动态滚屏走低延迟硬编保流畅，停稳 150ms 后补发脏区 4:4:4 无损/VP9-I444 瓦片**，三端一致实现 100% 像素级锐利文字，平均带宽仅 **1~8 Mbps**。

---

## 二、总体分层架构

```mermaid
flowchart TB
    subgraph App["my-remote-app (统一跨平台入口)"]
        UI["UI / 原生 1:1 HiDPI 渲染 (wgpu + egui / Tauri)"]
        Diag["网络诊断面板 (NAT / RTT / 链路模式 / 代理冲突检测)"]
    end

    subgraph Core["核心能力层 (Rust Crates)"]
        Media["my-remote-media\n(基于 RustDesk libs/scrap + VFR/脏矩形 4:4:4)"]
        Input["my-remote-input\n(基于 RustDesk libs/enigo + clipboard + Mac/Win 键位映射)"]
        Proto["my-remote-proto\n(帧协议 / 控制指令 / 心跳 / 诊断遥测)"]
    end

    subgraph Net["my-remote-net (Phase 1 优先打磨的组网底座)"]
        Nic["nic_filter: 物理出口网卡智能过滤"]
        Doh["doh: 直连 DoH 解析 (反 Fake-IP)"]
        Stun["stun_probe: 物理网卡直发 STUN & NAT 步长检测"]
        Pool["bootstrap_pool: 无服务器引导节点池健康优选"]
        Mesh["mesh: 内嵌 EasyTier (NetworkInstance / PeerManager) + QUIC 承载"]
    end

    UI --> Media
    UI --> Input
    Diag --> Net
    Media --> Proto
    Input --> Proto
    Proto --> Mesh
    Nic --> Stun
    Nic --> Mesh
    Doh --> Stun
    Doh --> Pool
    Pool --> Mesh
```

---

## 三、Workspace 目录规划

```text
d:\my_Remote\
├── Cargo.toml                      # Rust Workspace 根配置
├── LICENSE                         # GNU AGPL-3.0
├── README.md
├── docs/
│   └── ARCHITECTURE.md             # 本文档
├── crates/
│   ├── my-remote-proto/            # 共享通信协议定义（帧头、脏矩形块、键鼠事件、诊断模型）
│   ├── my-remote-net/              # 【Phase 1】组网与打洞核心（物理网卡过滤、DoH、真 STUN、节点池、EasyTier 内嵌）
│   ├── my-remote-media/            # 【Phase 2】采集与 4:4:4 编解码（复用 RustDesk libs/scrap + 停帧无损锐化）
│   ├── my-remote-input/            # 【Phase 3】输入注入与剪贴板（复用 RustDesk libs/enigo + libs/clipboard）
│   └── my-remote-app/              # CLI 诊断/启动器（Phase 1） -> 跨平台桌面 App（Phase 4）
└── vendor/                         # 【源码级可调试】git submodule / fork: easytier 与 rustdesk 底层子库
```

### 3.1 底层 Bug 可调试性保障（绝不使用黑盒二进制依赖）
- **源码级引入（`vendor/` + Cargo `path` / `[patch]`）**：将自己 Fork 的 `easytier` 和 `rustdesk` 底层子库直接放到 `vendor/` 中，在 `Cargo.toml` 以本地源码路径引入，而不是调预编译 `.exe` 或黑盒依赖。
- **全链路单步断点 Debug**：在 VS Code / RustRover 中可以直接从 `my-remote-app` 一路步进到 `vendor/easytier` 的打洞状态机或 `vendor/rustdesk/libs/scrap` 的 DXGI/ScreenCaptureKit/PipeWire 采集代码，修改后秒级增量重编。
- **Trait 分层隔离测试**：网络（`my-remote-net`）、采集编解码（`my-remote-media`）、输入（`my-remote-input`）、界面（`my-remote-app`）通过 Rust Trait 严格解耦；修画质/采集 Bug 可脱离网络本地环回测试，修打洞 Bug 可定向开启单模块日志（`RUST_LOG=easytier::connector::udp_hole_punch=debug`）。
- **同步上游修复**：通过 Git Fork 维护补丁分支，上游修复新系统兼容 Bug 时可 `git merge upstream/main` 平滑跟进。

### 3.2 UI 与功能定制自由度（完全抛弃 RustDesk Flutter UI，自研 UU 远程风格）
- **只借底层积木，零 UI 耦合**：本项目**完全不引入** RustDesk 沉重的 Flutter 界面和 `hbb_common` 业务外壳，只复用其底层纯 Rust 模块（`scrap` 抓屏编码、`enigo` 键鼠注入、`clipboard` 剪贴板）。
- **100% 自研仿 UU 远程交互与定制功能**：
  - **连接后极简悬浮球 / 顶部边缘吸附胶囊**：默认半透明自动收起，鼠标移近平滑展开毛玻璃抽屉面板（一键切画质/4:4:4 真彩/帧率/多屏/快捷键映射/隐私屏/实时 P2P 延迟与丢包）；
  - **推荐 UI 技术栈**：**Tauri 2（React/Vue + Tailwind 做仿 UU 远程精致 UI 与动效，改样式热更新极快）+ 原生 `wgpu` GPU 纹理直出渲染 2K/4K 画面**；或追求极致小体积时采用纯 Rust **`wgpu` + `egui`/`Slint`**。

### 3.3 全平台支持策略（优先聚焦 Win / macOS / Linux 三端双向互控）
- **当前主攻（Phase 1 ~ 4）**：**Windows / macOS / Linux 三端双向互控**。90% 逻辑下沉 Rust 核心层，系统差异隔离在 `#[cfg(target_os = "...")]` 条件编译中，后续通过 GitHub Actions 免费构建机自动产出三端安装包（`.msi` / `.dmg` / `.AppImage` / `.deb`）。
- **远期预留（Phase 5，暂缓实现）**：**Android 仅主控端**。当前仅在核心层保持“UI 与协议解耦、预留 EasyTier `no_tun` 无虚拟网卡直连能力”的架构边界，待桌面三端打磨稳定后，再基于 `UniFFI` + Kotlin Compose + `MediaCodec`/`SurfaceView` 接入。

---

## 四、基于 EasyTier 源码的 9 项关键改造与按需打洞策略

我们在本机实测中已经精准复现了 EasyTier 原版在开发者电脑上“有时通、有时不通”以及打洞包泄露进代理 TUN、海外 STUN 被上游透明代理污染、企业低端口对称 NAT 盲扫失败等根因，并已在 `vendor/easytier`（tag `v2.6.4`）源码级完成 9 项定点补丁（详见 [EASYTIER_PATCHES.md](file:///d:/my_Remote/docs/EASYTIER_PATCHES.md)）：

1. **全量 Socket 物理网卡硬绑定（根治 Clash TUN 二次 NAT）**：
   - 补丁 1/2/6 剔除 `198.18.0.0/15`（Clash Fake-IP）、`169.254.0.0/16`（APIPA）、`100.64.0.0/10`（CGNAT）、WSL/Hyper-V 及通过 Win32 `GetIfEntry` 识别的深信服 SSL VPN（`本地连接 / Sangfor VNIC`）；
   - 补丁 5 统一将 STUN 与 UDP 打洞链路中全部 8 处裸 `0.0.0.0` 绑定替换为 `bind_udp_v4_physical()`，在 Windows 上强制设置 **`IP_UNICAST_IF`**（macOS `IP_BOUND_IF` / Linux `SO_BINDTODEVICE`），彻底绕过 Clash `gvisor` TUN。
2. **反 Fake-IP 直连 DNS（DoH）与 STUN 净化**：
   - 在解析 STUN 服务器域名及引导节点域名时内置 DoH 解析并校验结果非 `198.18.0.0/15`（补丁 3 同步拦截 EasyTier 内置 STUN 解析中的 Fake-IP）。
3. **引导节点池自动优选与熔断**：
   - 启动前并发探测候选引导节点，自动剔除 `connect refused` / `handshake timeout` 的坏节点，消除僵尸 `FinWait2` 连接与路由收敛卡顿。
4. **双模式运行策略：默认「按需打洞 (`lazy_p2p`)」 vs 手动「常驻局域网组网」**：
   - **默认远控模式（`lazy_p2p = true`，未来 UI 默认行为）**：
     - **被控端（Host）**：平时仅维持 **1 条极轻量信令 TCP 长连接**（仅几 KB/分钟心跳，用于在设备列表显示在线状态与接收打洞唤醒信号），**空闲时 0 后台打洞、0 端口扫射**；
     - **主控端（Viewer）**：平时可完全断开，点击「远程连接」或向某台设备发起通信时，由 `PeerManager::mark_recent_traffic` 唤醒 `p2p_demand_notify`，**仅针对该目标设备**定向发起 P2P 打洞，远控结束后自动归于静默（远期纯远控模式还可叠加 `no_tun = true`，免拉起虚拟网卡）。
   - **手动常驻组网模式（`lazy_p2p = false` / `mesh-up` 开关）**：
     - 当用户手动打开「组网开关」时（替代 `easytier-gui`），拉起 Wintun 虚拟网卡（如 `10.126.126.x`），便于随时 SSH、局域网联机与文件互传；该模式同样可选叠加 `--lazy-p2p` 实现“虚拟网在线但平时不瞎打洞、访问哪台再打哪台”。

---

## 五、分阶段开发里程碑

### Phase 1：高可靠组网与打洞诊断底座（当前阶段，1~2 周）
- [x] 完成 `Cargo Workspace` 骨架与模块拆分
- [x] `my-remote-net` 落地核心 4 模块：
  - `nic_filter`（跨平台物理网卡识别与虚拟/代理网卡剔除）
  - `doh`（直连 DoH 解析，免疫 Clash Fake-IP）
  - `stun_probe`（绑定物理网卡直出探测真实公网 IP、NAT 类型及端口递增步长 Δ）
  - `bootstrap_pool`（引导节点并发健康检查与测速排序）
- [x] `my-remote-app doctor` 命令行诊断工具在 Windows 跑通（待 macOS/Linux 实机验证）
- [x] 引入 `vendor/easytier` 源码级内嵌库（`--features embedded-easytier`）+ 6 项物理网卡/反代理 TUN 补丁 + `--lazy-p2p` 按需打洞模式，成功独立替代官方 `easytier-gui` 完成组网

### Phase 2：2K/4K 4:4:4 写代码画质传输引擎（2~4 周）
- [ ] 引入 RustDesk `libs/scrap`（Win DXGI / macOS ScreenCaptureKit / Linux PipeWire+DRM）
- [ ] 在 `my-remote-net` 的 QUIC 通道上跑通 **VFR（按需刷新）+ 脏矩形增量传输**
- [ ] 实现 **双轨 4:4:4（动态硬编 + 停帧 150ms 无损 Zstd/VP9-I444 脏区锐化）**
- [ ] 用 `wgpu` 实现跨平台 **HiDPI / Retina 1:1 物理像素点对点渲染**

### Phase 3：三端互控、程序员快捷键与剪贴板（2 周）
- [ ] 集成 RustDesk `libs/enigo`（高优先级 QUIC 独立流传输键鼠指令）
- [ ] 集成 RustDesk `libs/clipboard`（双向文本/图片剪贴板）
- [ ] 实现 **Mac ↔ Win/Linux 开发模式键位智能映射**（一键切换 `Cmd` / `Ctrl` 策略）

### Phase 4：轻量桌面 UI、无人值守服务与打包发布（2~3 周）
- [ ] 桌面端设备列表（虚拟网内在线设备自动发现，免手输 IP/ID）
- [ ] 顶部网络诊断胶囊（直连 P2P / Mesh 跳板 / 中继 + NAT 类型 + 一键冲突排查）
- [ ] 三端后台守护进程注册（Win Service / macOS LaunchAgent / Linux systemd）与安装包构建
