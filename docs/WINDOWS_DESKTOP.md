# Windows 双机桌面联调

两台机器先接入已验收的 EasyTier 网络。将 `my-remote-phase2-win-x64.zip` 解压到各自的独立目录，在已登录、已解锁的 Windows 桌面打开普通 PowerShell。便携包里的 `my-remote-desktop.exe` 可以充当任一端。

## 从 .2 操作 .3

在 .3 的解压目录运行

```powershell
.\my-remote-desktop.exe desktop-host --bind 10.126.126.3:21180
```

在 .2 的解压目录运行

```powershell
.\my-remote-desktop.exe desktop-connect --addr 10.126.126.3:21180
```

在提示处粘贴 .3 本次启动显示的配对码。配对码绑定主机证书与随机会话口令，重启被控端后会更新。被控端每次接受一个控制会话。反方向使用时，在 .2 开 `desktop-host --bind 10.126.126.2:21180`，在 .3 开 `desktop-connect --addr 10.126.126.2:21180`。

## 查看和操控

- 画面取自主显示器。窗口内一个物理像素对应远端一个物理像素，标题栏显示实际呈现 FPS、压缩视频载荷码率及 QUIC RTT。桌面像素稳定时，视频可以降到 0 FPS，连接仍会保活。
- 若远端桌面大于窗口，按一次 **Scroll Lock**，用方向键移动视口，再按一次恢复键鼠操控。窗口外及画面留白处的点击不会落到远端。只查看时可在连接命令末尾加 `--view-only`。
- 查看窗口使用本地光标定位。远端单独的硬件光标形状和位置暂未同步。
- 关闭查看窗口结束当前会话。在被控端按 **Ctrl+C** 结束共享。失焦或断开时会释放本次会话按下的键和鼠标按钮。锁屏、切换 Windows 桌面或改变显示模式导致采集中断时，可在桌面恢复后重新连接。
- 双机验收时可在远端打开临时文本文件，检查红蓝细字、滚动、拖选、Shift+方向键及 Ctrl+C/V，再切换本地窗口确认修饰键释放。此处 Ctrl+C/V 使用远端自己的剪贴板。双向剪贴板同步留待后续实现。

## 开发机复现

先按 `docs/HANDOFF_PHASE2.md` 第 4 节设置 D 盘 Rust、protoc 和 DLL 环境变量，在仓库根目录运行

```powershell
$env:CARGO_TARGET_DIR = 'D:\my_Remote\target\phase2'
cargo build --locked --release -j 3 -p my-remote-app
cargo test --locked --release -j 3 --workspace
```

生成的 `target\phase2\release\my-remote-app.exe` 可直接运行上述子命令。该构建使用现有组网进程提供的 IP 链路。原 `host` / `connect --frames` 仍用于合成图像和模拟输入压测。
