# Android 主控端

Lucidesk Android 可打开电脑主屏并发送鼠标、滚轮、文字和快捷键。连接复用桌面 QUIC 协议及 4:4:4 瓦片串流。APK 面向 Android 8.0 或更新版本，包含 arm64 和 x86_64。

## 下载

在电脑的「设备 → 手机远控」展开「下载 Android App」，扫码打开 GitHub 发布页，从 **Assets** 下载 `my-remote-android.apk`。安装后可在 Android 首页点击「检查更新」，发现新版时可下载官方 APK，再用系统安装器确认升级。

## 连接电脑

### 局域网扫码

两台设备接入互通的局域网，电脑端打开「允许被控」。进入「设备 → 手机远控」，点击「生成局域网连接码」，在手机 App 点「扫码连接」并扫描。电脑绑定物理网卡上的临时 UDP 端口，连接码包含地址、TLS 证书指纹和会话凭据。连接码 5 分钟内有效，完成一次配对后失效。电脑可随时点「取消」或「结束共享」。

### 手动配对

桌面和手机两端都展开「手动输入」。在手机选择「局域网配对」，填桌面显示的 IPv4:端口与完整桌面配对码后连接。已有的 `desktop-host` 命令行配对也可继续使用。

### 临时协助

按[临时协助部署说明](TEMPORARY_ASSISTANCE.md)配置 HTTPS 协助服务器。电脑端进入「设备 → 手机远控」并点击「生成临时协助码」，手机扫码提交申请。也可在手机手动填写服务器地址和 8 位远控码。电脑端接受申请后开始共享主屏。服务器中继双方的加密 QUIC 数据包。

## 操作

- 连接后自动横屏并隐藏系统栏。画面按原比例铺满手机屏幕。「工具 → 完整画面」可显示被裁切的边缘。
- 点按为左键，长按为右键，单指移动可拖动。
- 双指捏合缩放。初始比例下双指上下滑为滚轮，放大后双指移动可平移画面。
- 「键盘」发送手机上输入的文字，「快捷键」提供方向键、退格、Ctrl+V 等。Windows 被控端需要包含本次改动才能接收键盘布局无法直接生成的 Unicode 字符。
- 转入后台时结束当前会话。应用记住上次填写的两类连接地址，配对凭据仅用于本次连接。

## 构建

准备 JDK 17、Gradle 8.13、Android SDK 36、Build Tools 35.0.0 和 NDK 28.2.13676358。让 Gradle 通过 `ANDROID_HOME` 或 Android Studio 生成的 `android/local.properties` 找到 SDK。随后在仓库根目录执行下面的命令。

```text
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked --version 4.1.2
gradle --project-dir android :app:assembleDebug
```

调试 APK 位于 `android/app/build/outputs/apk/debug/app-debug.apk`。Android 构建会先生成两种 ABI 的 Rust 库，再打包到 APK。

### 发布签名 APK

维护者可在 GitHub 仓库的 Actions secrets 中配置以下两项。后续 Release 会附上签名后的 `my-remote-android.apk`。

- `ANDROID_RELEASE_KEYSTORE_BASE64` 为单行 Base64 编码的 PKCS#12 密钥库，包含一个签名私钥条目。
- `ANDROID_RELEASE_KEYSTORE_PASSWORD` 为密钥库和私钥条目的共同密码。

后续版本使用同一签名密钥，用户即可覆盖安装。两项都为空时仅发布桌面安装包。

发布流程使用 Release 版本作为 Android 的 `versionName`。`versionCode` 由主版本乘以 1,000,000、次版本乘以 1,000、再加上补丁版本得到。次版本和补丁版本各最多三位，`versionCode` 范围为 1 到 2,100,000,000。

## 真机验收

1. Android 与 Windows 连接同一局域网。分别扫码和手动配对，确认电脑画面、点击、拖动、滚动和文字输入。检查错误码、过期码、取消后重扫和已使用的配对码。
2. 改用手机蜂窝数据，扫描临时协助码。确认电脑端同意后才出图，拒绝或结束协助时手机返回连接页。
3. 确认从竖屏连接后自动进入横屏、系统栏隐藏。切换完整画面和铺满，检查触控落点及缩放。按住拖动时切换应用，确认 Windows 释放鼠标。
4. 在手机检查更新，验证已是最新版、存在新版本和 GitHub 无法访问时的提示。通过旧版正式 APK 验证新版可覆盖安装。
