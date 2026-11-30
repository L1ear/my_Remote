# Windows 隐私屏保与断开后自动锁屏

## 功能概览

Lucidesk 为 Windows 被控端提供会话级**隐私屏保（Privacy Screen Curtain）**与**断开后自动锁屏（Auto-Lock on Disconnect）**双重保护：

- **被控端设置页默认策略**：在主工作台「设置 -> 被控访问安全策略」中可分别配置「被控时默认开启隐私屏保」与「远控断开后自动锁定系统屏幕」（默认均关闭，修改后同步至机器级服务配置并免重启热生效）。
- **主控端悬浮条实时控制**：远控会话期间点击顶部悬浮胶囊的「隐私」按钮，可实时开关隐私屏保、切换断开自动锁屏，或一键执行「立即锁屏并断开」。

| 功能 | 运行行为 |
| --- | --- |
| 隐私屏保 | 在被控端所有物理显示器覆盖深色置顶遮罩并拦截现场物理键鼠误触，主控端正常查看并操控底层桌面。现场人员按 `Ctrl + Alt + End` 可立即终止远控并锁定本机。 |
| 断开后自动锁屏 | 无论主控端主动断开、关闭窗口、主控崩溃、网络超时还是系统服务停止，被控端均自动锁定交互会话，且在确认进入系统锁屏后再撤除隐私遮罩，全程零桌面闪现。 |

## 架构与实现要点

1. **零黑屏防录制遮罩（`crates/my-remote-app/src/win_privacy.rs`）**
   - 通过 `RtlGetVersion` 与 `DwmIsCompositionEnabled` 校验 Windows 10 2004（Build 19041+）及 DWM 合成状态。
   - 先以隐藏态创建覆盖每块物理屏的 `WS_POPUP`（`WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`）窗口，完成 `SetLayeredWindowAttributes(255)` 与 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 校验通过后再调用 `ShowWindow(SW_SHOWNOACTIVATE)`，确保零遮罩帧混入 DXGI Desktop Duplication。
   - GDI 兜底采集（`crates/my-remote-media/src/dxgi.rs`）在普通桌面下使用纯 `SRCCOPY`（仅安全桌面保留 `CAPTUREBLT`），即使回退 GDI 也不会录进本地遮罩层。
   - 拦截 `WM_WINDOWPOSCHANGING` 阻止 `Win+D` 隐藏遮罩，并通过 500ms 巡检自适应分辨率热切换、显示器热插拔及 `Winlogon` 安全桌面状态回报。

2. **远程注入签名与现场键鼠防误触（`crates/my-remote-input/src/win32.rs`）**
   - `WindowsInjector` 为所有远程 `SendInput` 事件写入 `LUCIDESK_INJECTED_EXTRA_INFO` 标识。
   - 被控端隐私线程挂载 `WH_KEYBOARD_LL` 与 `WH_MOUSE_LL`，无条件放行远程注入事件与 `Ctrl + Alt + Del`，放行遮罩激活前已按下的物理键 `KEYUP` 防止卡键，吞掉其余现场物理鼠标/键盘输入，并在捕获物理 `Ctrl + Alt + End` 时触发会话紧急中止与锁屏。

3. **兼容普通用户与 `SYSTEM` 服务的可靠锁屏及零闪现收尾（`crates/my-remote-app/src/desktop.rs`）**
   - 仅在鉴权通过并取得单会话控制许可后才激活本次会话的隐私与锁屏状态；若默认开启隐私屏保，先完成物理屏遮挡再开放视频与输入流。
   - 会话结束收尾时：先在遮罩覆盖状态下还原原始分辨率与 DPI 缩放，随后在独立系统线程内（针对 `SYSTEM` 服务助手优先通过 `WTSQueryUserToken` + `ImpersonateLoggedOnUser` 模拟交互用户调用 `LockWorkStation`，超时未锁则以 `WTSDisconnectSession` 内核级兜底）触发锁屏，轮询 `WTSSessionInfoEx` / `Winlogon` 确认锁屏生效后再销毁遮罩窗并释放会话许可。
