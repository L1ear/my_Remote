# Linux 被控端的 Wayland 共享

在已登录的 Wayland 会话中启动 my_Remote。主控端通过鉴权后，被控端会出现系统共享对话框。选择一块显示器，按需允许键鼠控制。默认每次连接都需要现场确认，暂不支持登录屏幕和多屏切换。用户可以随时通过系统停止共享。

程序检测 `WAYLAND_DISPLAY` 和 `XDG_SESSION_TYPE`。即使 XWayland 同时提供 `DISPLAY`，也使用 RemoteDesktop 与 ScreenCast 门户。系统需要支持这两个接口的桌面门户后端和可用的 PipeWire 服务。Debian 包另外安装 Python D-Bus、PyGObject 和 GStreamer 运行依赖。原生 X11 会话继续使用 XGetImage 和 XTest。

## 可选的授权复用

仅在信任整个私人网络、主控端地址固定时启用。将一个主控端虚拟 IP 写入被控用户的 `~/.config/my_Remote/wayland-restore-peer`（纯文本，单行）。首次仍需本人确认。地址可能被重新分配，不能证明硬件身份。只有通过私人网络鉴权且来源地址匹配的桌面会话才会请求复用，临时协助与配对码连接不参与。

RemoteDesktop v2 门户决定是否允许复用。系统拒绝保存或撤销授权后，可能再次弹窗。锁屏、注销和登录界面仍受系统限制。每次成功授权后，程序将门户返回的单次令牌按网络和来源地址分开保存在 `~/.config/my_Remote/wayland-grants/`，仅当前用户可读。停用时结束共享，删除上述配置文件和令牌目录，并在系统中撤销共享权限。

回归时检查首次授权、断开重连、拒绝、撤销、其他地址以及临时协助。极速视频模式需在动态画面下检查首帧、连续解码和模式切换后的关键帧。

## 回归检查

1. 在 GNOME Wayland 接受共享，确认主控端能看到连续画面，只有一个指针。以 150% 缩放检查四角、拖拽和键盘组合键。仅授予查看权限时检查键鼠没有生效。
2. 拒绝共享，确认主控端收到错误，随后能重新连接。等待授权期间取消连接，检查弹窗消失。旧版主控端仅等待约 15 秒。
3. 从系统停止共享，确认连接退出。再次连接后由主控端断开，检查系统共享指示灯熄灭。
4. 在原生 X11 会话连接，确认无需门户授权并能操作桌面。在全新 Ubuntu 桌面用 apt 安装 deb，检查 `parec`、`pactl` 和 `pacat` 可以运行。

## XWayland 窗口失焦

GNOME Wayland 上曾在主窗口失焦时出现 `GLXBadWindow`，随后 winit 在 `Failed to unfocus input context` 处退出。Linux GUI 在 Wayland 会话默认设置 `WEBKIT_DISABLE_COMPOSITING_MODE=1` 和 `WEBKIT_DISABLE_DMABUF_RENDERER=1`。显式设置的环境变量优先。此兼容处理只针对 WebKitGTK 界面，不影响 FFmpeg 编码器选择。

回归时反复切换到其他窗口，打开系统共享对话框再取消，确认 GUI 和 UDP 21180 监听仍在。再次连接后检查画面和键鼠。

## 双击连接时解锁现有桌面

Windows、macOS、Linux 主控可选用系统 OpenSSH。默认关闭。仅在受信任的主控上启用，**解锁也会让现场人员看到并操作原桌面**。不保存登录密码。仅适用于已登录的本地 Wayland 会话，不能用于重启后的首次登录。Windows 和 macOS 被控端保留系统登录验证。

1. 按上文配置共享授权复用，将被控用户的 `~/.config/my_Remote/wayland-restore-peer` 设为主控的私人网络 IPv4。确保 SSH 看到同一来源地址，且该用户有权通过 logind 解锁自己的会话。
2. 在主控上预先核实被控机 SSH 主机密钥，配置可非交互登录的个人密钥。在用户的 .ssh 目录创建仅本人可写的 `lucidesk-192.0.2.5.json`（替换为被控机实际虚拟 IP）。Windows 使用用户配置文件下的 .ssh 目录。示例配置如下。

```json
{"user":"alice","identity":"id_ed25519","known_hosts":"known_hosts","host_alias":"lab-linux"}
```

文件名均相对于 .ssh，host_alias 应匹配已核实的主机记录。程序忽略常规 SSH 配置。只读和协助连接不触发解锁。双击普通设备卡连接，若验证失败请检查 SSH 和会话状态。即使之后画面协商失败，实体屏幕也可能已经解锁。删除本地 JSON 可关闭自动解锁，撤销 SSH 授权还需在被控机移除相应公钥。

在“私人网络”中保存本机设备名会重新组网，后台服务也需升级。设备卡上的备注仅保存在本地，清空可恢复显示对方名称。两种名称均不用于身份验证。

### 测试选项

* 在被控端启动 GUI 时设置 `LUCIDESK_LOCAL_POINTER=1` 可让 Wayland 共享画面不含光标，主控端直接绘制系统箭头。先确认 ScreenCast 的 AvailableCursorModes 包含 Hidden 位（1）。本选项不会加快应用响应，不能反映远端光标形状和现场鼠标位置。默认继续使用嵌入光标模式。
* 主控端 SSH 配置的可选字段 `"workspace":true` 适用于已单独部署工作桌面助手的机器。仅当 seat0 处于 greeter 时，主控在建立 QUIC 之前通过 SSH 调用被控用户的 `~/.local/libexec/lucidesk-workspace prepare`，连接后调用同一程序的 `check`。助手必须自行验证座席、来源和用户，且仅在独立工作桌面就绪时返回成功。未配置助手时请省略此字段。需要系统组网和 SSH 在登录前可用。这个过程不会登录实体桌面。独立桌面使用同一账号的文件，切换到实体桌面前先保存工作。

### PipeWire 光标形状同步（试验功能）

构建 Debian 包时安装 libpipewire-0.3-dev、pkg-config 和 C 编译器。打包脚本将可选助手 lucidesk-pw 放在 my-remote-app 同一目录。被控 GUI 同时设置 LUCIDESK_LOCAL_POINTER=1 和 LUCIDESK_POINTER_METADATA=1，即可在门户支持 Metadata 时请求光标位图。主控沿用既有的 CursorShape 消息，以本地指针位置绘制远端位图和热点。未找到助手或门户不支持 Metadata 时沿用本地箭头。

助手只通过本次授权产生的文件描述符和节点读取单屏共享，限定 MemFd 和 BGRx/BGRA。若合成器不支持该格式，取消 LUCIDESK_POINTER_METADATA，重启 GUI 即可恢复 GStreamer 路径。暂不跟踪现场人员的指针位置。
