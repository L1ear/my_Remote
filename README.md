# my_Remote

面向 **Windows / macOS / Linux 三端双向互控** 的开源远程桌面软件，聚焦于：

- **高可靠 P2P 组网**：基于 [EasyTier](https://github.com/EasyTier/EasyTier) 深度定制，内置**物理网卡强制绑定**与 **DoH 反 Fake-IP**，彻底解决代理软件 TUN（如 Clash/Mihomo）、公司 VPN 与多虚拟网卡导致的打洞玄学问题；
- **零服务器成本开箱即用**：支持公共引导节点池自动测速优选，同时支持一键切换私有节点；
- **2K/4K 4:4:4 写代码画质**：复用 [RustDesk](https://github.com/rustdesk/rustdesk) 底层跨平台采集/输入模块，结合 **VFR 按需刷新 + 脏矩形停帧无损锐化**，在低带宽下提供像素级锐利文字。

## Android 主控端

在 Lucidesk Android 内扫描电脑的手机远控码，首次确认绑定后可直接重连。预置手机中继的版本支持跨网直连和中继回退。构建 APK、连接和验收步骤见 [Android 主控端](docs/ANDROID_VIEWER.md)。

## 临时协助

两端使用同一协助服务器时，被控端可以生成一次性远控码。主控端输入该码，被控端确认后即可共享屏幕和键鼠。部署与使用见 [临时协助](docs/TEMPORARY_ASSISTANCE.md)。

## 远控画质

被控端有多块屏幕时，远控窗口左上方会并排显示「屏幕 1」「屏幕 2」等标签。像浏览器一样，点击标签即可切换，将标签拖出标签栏即可分窗，把两块远端屏幕分别放到本地双屏上。全屏时可在顶部悬浮工具栏操作屏幕标签。

点击标签上的 × 或关闭独立窗口，只关闭对应屏幕的视图，另一块屏幕可继续操作。点击标签栏的「+」可重新打开已关闭的屏幕。关闭最后一个窗口会结束会话。

通过「我的设备」连接后，展开远控工具栏的「分辨率与缩放」。两端都支持桌面协议 v12 或更新版本时，每个远端屏幕默认使用 **8 Mbps 的 H.264 目标码率与 60 FPS 的采集上限**。主副屏可各自选择 4、8、14、30 Mbps 和 15、30、60 FPS。主控端会按设备和远端屏幕编号自动保存设置，下次连接同一设备时恢复。

码率档位用于 H.264 视频，实际流量随画面变化。纯无损模式和无损回退使用瓦片压缩，仍遵守所选采集帧率上限。

## 文件传输

两端使用支持桌面协议 v13 的 Lucidesk，在被控端打开「设置 → 访问安全 → 允许文件传输」，保存后从「我的设备」建立远控。在主控端工作台的会话栏点击「文件传输」，左侧浏览本机目录，右侧浏览远端目录。选中文件后点击「上传到远端」或「下载到本机」，文件保存到对应一侧当前打开的目录。

队列支持多选文件、暂停、继续和取消。接收端在文件完整接收后保存，同名文件会保留。只有启用了该设置的私人设备远控会话可以传输文件。Windows 被控服务按当前登录用户权限访问磁盘，注销或切换登录用户会结束该文件传输会话。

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
