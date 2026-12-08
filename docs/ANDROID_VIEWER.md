# Android 完整主控端

Lucidesk Android 定位为**与桌面端能力对齐的完整主控端**（仅手机连电脑，不含任何被控端或系统服务功能）。支持私人 P2P 自动发现、无 VPN 用户态直连、扫码同步网络配置、P2P 优先临时协助、多屏/虚拟屏、远端隐私屏保与锁屏、硬件 H.264 + 4:4:4 混合串流、实时网络遥测与 OSD、双向文件传输与剪贴板同步，以及应用内检查更新。APK 面向 Android 8.0（API 26）或更新版本，包含 `arm64-v8a` 与 `x86_64`。

## 核心能力

### 1. 私人 P2P 网络（免抢占系统 VPN）
- 内嵌 `vendor/easytier` 并运行在 **`no_tun` 用户态模式**，不申请 Android `VpnService`，不干扰手机原有代理/VPN 应用。
- 发起远控或文件传输时，自动通过 EasyTier `ConfigRpc` 动态创建本地回环 UDP 端口转发（`127.0.0.1:<ephemeral> -> <pc_virtual_ip>:21180`），配合自定义 TLS SNI 校验（真实虚拟 IP SAN + 私人网络根 CA / TOFU 指纹固定），断开后自动清理转发规则。
- 在「设置 → 扫码同步电脑网络配置」或首页扫码按钮扫描电脑端生成的 `lucidesk://mesh?...` 二维码，即可一键同步网络名、密钥、引导节点与协助服务器并自动发现同网电脑。

### 2. 扫码与临时协助（P2P 优先、中继兜底）
- 兼容 `lucidesk://connect?mode=lan&...`（局域网配对）、`lucidesk://connect?mode=assist&...`（8 位临时协助）及 `lucidesk://mesh?...`（私人网络同步）。
- 8 位远控码临时协助在电脑确认后优先尝试 UDP P2P 打洞直连，受限网络自动无缝回退到 WebSocket 中继。

### 3. 完整主控会话功能
- **多屏与虚拟屏**：顶部状态胶囊支持多显示器一键切换与 `+` 快捷添加虚拟扩展副屏；控制中心「显示」页支持物理主屏 / 独占虚拟屏 / 扩展虚拟副屏、一键安装远端 Parsec VDD 驱动、切换远端分辨率与适配手机比例、断开恢复原分辨率。
- **控制与远端隐私**：支持键鼠控制 / 只读模式切换、远端物理屏隐私屏保、Ctrl+Alt+Del 安全注意序列、释放卡键、断连自动锁屏与立即锁屏并断开。
- **画质与解码**：支持极速视频 4:2:0、混合锐化（动态 H.264 + 静止 4:4:4 无损瓦片）、纯无损 4:4:4 三档模式，以及 4–30 Mbps 码率与 15/30/60 FPS 调节。Android 侧采用 `MediaCodec` 硬件 H.264 解码 + Rust JNI `YUV_420_888 → ARGB_8888` 脏矩形合成；若设备硬件解码异常会自动降级至纯 4:4:4 瓦片确保画面可用。
- **实时网络遥测与 OSD**：1Hz 采集 RTT、抖动、丢包率、FPS 与实时码率，控制中心「网络」页展示延迟曲线，右下角常驻 OSD 支持「单行胶囊 / 双行卡片」切换。
- **双向文件传输与剪贴板**：支持在竖屏「传输」Tab（不切横屏）或横屏会话侧边抽屉浏览远端磁盘、新建文件夹、多选下载至手机目录，或通过系统文件选择器批量上传手机相册与文档；支持双向文本剪贴板同步。

## 方向与视觉规范（融合风格 · Apple Glass × M3）
- **主界面（竖屏）**：锁定竖屏，底部悬浮 4 Tab 胶囊栏（**设备 / 协助 / 传输 / 设置**），支持浅色 / 深色 / 跟随系统与 6 种强调色即时切换，右上角与设置页均提供应用内 GitHub Release APK 检查更新（长按「软件更新」可配置镜像前缀）。
- **远控会话（横屏）**：进入远控自动切换 `SCREEN_ORIENTATION_SENSOR_LANDSCAPE` 并沉浸隐藏系统栏（适配挖孔屏），提供顶部多屏状态胶囊、右侧竖向悬浮控制条（3 秒自动淡出）、右侧控制中心 / 快捷键与输入 / 文件抽屉（左侧保留远端画面可见）、底部单行手势提示与右下角网络 OSD；断开后自动恢复竖屏。

## 构建

准备 JDK 17、Gradle 8.13、Android SDK 36、Build Tools 35.0.0、NDK 28.2.13676358 以及 `protoc`（用于编译内嵌 EasyTier 的 protobuf 定义）。随后在仓库根目录执行：

```text
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked --version 4.1.2
gradle --project-dir android :app:assembleDebug
```

Gradle 的 `buildRust` 任务会自动以 `--features embedded-easytier --locked` 编译 `arm64-v8a` 与 `x86_64` 的 `libmy_remote_android.so` 并打包进 APK（`android/app/build/outputs/apk/debug/app-debug.apk`）。

### 发布签名 APK

维护者在 GitHub 仓库的 Actions secrets 中配置 `ANDROID_RELEASE_KEYSTORE_BASE64`（PKCS#12 Base64）与 `ANDROID_RELEASE_KEYSTORE_PASSWORD` 后，发版工作流会自动签名并随 Release 发布 `my-remote-android.apk`。
