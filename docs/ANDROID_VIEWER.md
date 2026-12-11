# Android 主控端

Lucidesk Android 可打开电脑主屏并发送鼠标、滚轮、文字和快捷键。连接复用桌面 QUIC 协议及 4:4:4 瓦片串流。APK 面向 Android 8.0 或更新版本，包含 arm64 和 x86_64。

## 下载

在电脑的「设备 → 手机远控」展开「下载 Android App」，扫码打开 GitHub 发布页，从 **Assets** 下载 `my-remote-android.apk`。安装后可在 Android 首页点击「检查更新」，发现新版时可下载官方 APK，再用系统安装器确认升级。

## 连接电脑

### 扫码绑定和连接

1. 电脑保持 Lucidesk 桌面应用运行（可缩到托盘），打开「允许被控」，进入「手机远控」，点击「生成远控码」。
2. 在 Android 的 Lucidesk 中点「扫码连接」，扫描电脑上生成的二维码。二维码 5 分钟内有效，提交一次绑定申请后即失效。
3. 在电脑核对申请中的手机型号，确认是自己的手机后选择「允许并绑定」。手机会进入远控画面。
4. 以后从 Android 首页的「已绑定电脑」点击电脑名称即可连接。电脑上的「解除绑定」会中止该手机的会话并撤销重连权限。

客户端先尝试局域网直连。配置手机中继的版本可在跨网时尝试 UDP 直连，失败后自动通过加密中继连接。二维码含有所需地址，手机端无需填写服务器。未预置中继且无已有协助服务器时，二维码仅适用于互通的局域网。两端需要支持统一远控码的版本。

### 与旧版本连接

Android 仍可识别旧版 Lucidesk 的局域网连接码和临时协助码。也可展开「手动输入」，按旧版桌面页面或命令行提示填写配对信息。

## 操作

- 连接后自动横屏并隐藏系统栏。画面按原比例铺满手机屏幕。「工具 → 完整画面」可显示被裁切的边缘。
- 点按为左键，长按为右键，单指移动可拖动。
- 双指捏合缩放。初始比例下双指上下滑为滚轮，放大后双指移动可平移画面。
- 「键盘」发送手机上输入的文字，「快捷键」提供方向键、退格、Ctrl+V 等。Windows 被控端需要包含本次改动才能接收键盘布局无法直接生成的 Unicode 字符。
- 转入后台时结束当前会话。应用记住上次填写的两类连接地址，已绑定设备保留在本机，旧版临时协助凭据仅用于当次连接。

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

1. Android 与电脑连接到互通的 Wi-Fi 或有线局域网，生成远控码并扫码。确认电脑批准前手机无画面，批准后可查看画面、点击、拖动和输入。
2. 清除这次绑定后切换手机至蜂窝数据，用同一入口生成新码。分别在 UDP 可用和阻断 UDP 的测试网络验证跨网直连与自动回退。
3. 断开并重启 App 或桌面应用，从「已绑定电脑」重连。电脑解除绑定后，确认当前会话结束，旧绑定无法重连。
4. 检查过期、重复扫描、拒绝、取消以及中继不可用时的提示。切换应用后确认会话结束并释放鼠标。
5. 在手机检查更新，确认已是最新版、存在新版本、GitHub 无法访问和旧版正式 APK 覆盖安装的行为。
