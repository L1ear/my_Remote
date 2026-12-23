# Linux 被控端的 Wayland 共享

在已登录的 Wayland 会话中启动 my_Remote。主控端通过鉴权后，被控端会出现系统共享对话框。选择一块显示器，按需允许键鼠控制。每次连接都需要现场确认，暂不支持登录屏幕、无人值守和多屏切换。用户可以随时通过系统停止共享。

程序检测 `WAYLAND_DISPLAY` 和 `XDG_SESSION_TYPE`。即使 XWayland 同时提供 `DISPLAY`，也使用 RemoteDesktop 与 ScreenCast 门户。系统需要支持这两个接口的桌面门户后端和可用的 PipeWire 服务。Debian 包另外安装 Python D-Bus、PyGObject 和 GStreamer 运行依赖。原生 X11 会话继续使用 XGetImage 和 XTest。

## 回归检查

1. 在 GNOME Wayland 接受共享，确认主控端能看到连续画面，只有一个指针。以 150% 缩放检查四角、拖拽和键盘组合键。仅授予查看权限时检查键鼠没有生效。
2. 拒绝共享，确认主控端收到错误，随后能重新连接。等待授权期间取消连接，检查弹窗消失。旧版主控端仅等待约 15 秒。
3. 从系统停止共享，确认连接退出。再次连接后由主控端断开，检查系统共享指示灯熄灭。
4. 在原生 X11 会话连接，确认无需门户授权并能操作桌面。在全新 Ubuntu 桌面用 apt 安装 deb，检查 `parec`、`pactl` 和 `pacat` 可以运行。

## XWayland 窗口失焦

GNOME Wayland 上曾在主窗口失焦时出现 `GLXBadWindow`，随后 winit 在 `Failed to unfocus input context` 处退出。Linux GUI 在 Wayland 会话默认设置 `WEBKIT_DISABLE_COMPOSITING_MODE=1` 和 `WEBKIT_DISABLE_DMABUF_RENDERER=1`。显式设置的环境变量优先。此兼容处理只针对 WebKitGTK 界面，不影响 FFmpeg 编码器选择。

回归时反复切换到其他窗口，打开系统共享对话框再取消，确认 GUI 和 UDP 21180 监听仍在。再次连接后检查画面和键鼠。
