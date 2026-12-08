# Android 主控端

Lucidesk Android 可打开电脑主屏并发送鼠标、滚轮、文字和快捷键。连接复用桌面 QUIC 协议及 4:4:4 瓦片串流。APK 面向 Android 8.0 或更新版本，包含 arm64 和 x86_64。

## 下载

在电脑的「设备 → 手机远控」扫码打开 GitHub 发布页，从 **Assets** 下载 `my-remote-android.apk`。该文件随启用 Android 签名的版本发布。

## 连接电脑

### 局域网配对

让两台设备加入互通的局域网。在电脑上运行桌面程序的 `desktop-host` 命令，示例中的地址替换为电脑实际的局域网 IPv4。使用自定义端口可与电脑已有的远控服务并行。

```powershell
.\my-remote-app.exe desktop-host --bind 192.168.1.20:21181
```

在 Android 的「局域网配对」页填写 `192.168.1.20:21181` 和电脑本次启动打印的整段桌面配对码。配对码包含证书指纹与会话凭据。保持电脑端命令运行即可重新连接。局域网入口使用指定地址的 UDP 端口。

### 临时协助

按[临时协助部署说明](TEMPORARY_ASSISTANCE.md)配置同一台 HTTPS 协助服务器。电脑端生成 8 位远控码，Android 在「临时协助」页填入服务器地址和远控码。电脑端接受申请后开始共享主屏。服务器中继双方的加密 QUIC 数据包。

## 操作

- 点按为左键，长按为右键，单指移动可拖动。
- 双指捏合缩放。适应屏幕时双指上下滑为滚轮，放大后双指移动可平移画面。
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

1. Android 与 Windows 连接同一局域网。输入配对码，确认电脑画面、点击、拖动、滚动和文字输入。改用错误配对码时应提示连接失败。
2. 改用手机蜂窝数据，通过临时协助连接。确认电脑端同意后才出图，拒绝或结束协助时手机返回连接页。
3. 横竖屏切换后确认画面可完整显示，缩放后点击仍落在对应的远端位置。按住拖动时切换应用，确认 Windows 释放鼠标。
