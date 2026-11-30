# my_Remote

面向 **Windows / macOS / Linux 三端双向互控** 的开源远程桌面软件，聚焦于：

- **高可靠 P2P 组网**：基于 [EasyTier](https://github.com/EasyTier/EasyTier) 深度定制，内置**物理网卡强制绑定**与 **DoH 反 Fake-IP**，彻底解决代理软件 TUN（如 Clash/Mihomo）、公司 VPN 与多虚拟网卡导致的打洞玄学问题；
- **零服务器成本开箱即用**：支持公共引导节点池自动测速优选，同时支持一键切换私有节点；
- **2K/4K 4:4:4 写代码画质**：复用 [RustDesk](https://github.com/rustdesk/rustdesk) 底层跨平台采集/输入模块，结合 **VFR 按需刷新 + 脏矩形停帧无损锐化**，在低带宽下提供像素级锐利文字。

## 临时协助

两端使用同一协助服务器时，被控端可以生成一次性远控码。主控端输入该码，被控端确认后即可共享屏幕和键鼠。部署与使用见 [临时协助](docs/TEMPORARY_ASSISTANCE.md)。

## 架构与补丁文档

- Windows 真实桌面查看与控制、.2 / .3 启动命令与验收方法见 [Windows 双机桌面联调](docs/WINDOWS_DESKTOP.md)。

- 架构与分阶段路线图：[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)
- EasyTier v2.6.4 源码级 9 项补丁说明：[docs/EASYTIER_PATCHES.md](docs/EASYTIER_PATCHES.md)

## 快速开始（Phase 1：网络诊断与自研内嵌组网）

```bash
# 1. 运行本机全链路网络诊断（物理网卡识别 + 反 Fake-IP DoH + 物理出口真实 NAT/步长探测 + 引导节点测速）
cargo run -p my-remote-app -- doctor --peer tcp://dreamlife.indevs.in:11010 --preview-config

# 2. 编译带自研加固版 EasyTier 的二进制（建议 -j 4 控内存）
cargo build --release -j 4 -p my-remote-app --features embedded-easytier

# 3. 启动按需打洞组网（空闲时不主动发打洞包，发起连接时再定向打洞；去掉 -LazyP2p 为常驻全量组网）
.\scripts\run_mesh.ps1 -Network <你的网络名> -Secret <你的密钥> -LazyP2p
```

## 开源协议

本项目计划采用 **GNU AGPL-3.0** 协议发布（兼容 EasyTier LGPL-3.0 与 RustDesk AGPL-3.0 底层组件）。
