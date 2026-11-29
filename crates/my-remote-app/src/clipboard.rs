//! 跨平台双向文本剪贴板同步（接入 `ControlMsg::ClipboardText`）
//!
//! 设计要点：
//! - 每个活动会话独占一条轻量后台线程并复用单个 `arboard::Clipboard` 实例（保证 Linux X11 Selection 持有不丢失）；
//! - 基于事件通道 `recv_timeout` 驱动：远端下发、窗口重新聚焦 (`Poke`) 与关闭 (`Stop`) 均毫秒级即时唤醒，杜绝 `Drop::join()` 长时间阻塞；
//! - Windows 下优先通过零开销 `GetClipboardSequenceNumber()` 探测变更，仅在 `ClipboardOccupied` 时重试，绝不在图片/文件剪贴板下空转重试；
//! - `ClipboardSyncTracker` 采用「I/O 成功后提交 + 换行符规范化比对」防回环机制，支持只读模式实时暂停出站同步。

use my_remote_proto::ControlMsg;
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// 单次同步的文本剪贴板上限（512 KiB，防止超大文本阻塞控制流）
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 512 * 1024;

/// 控制流单帧读取上限（1 MiB，兼容 512 KiB UTF-8 剪贴板文本与光标/显示器状态消息）
pub const CONTROL_MSG_MAX_BYTES: usize = 1024 * 1024;

/// 仅用于去重比较的换行符规范化（`\r\n` / `\r` -> `\n`），避免 Windows 剪贴板管理器/Office 自动改写换行触发跨系统二次回弹
fn normalize_for_dedup(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// 纯逻辑防回环状态机（独立拆分以便跨平台无头 CI 单元测试）
///
/// 采用「先判定、I/O 真正成功后再 `commit`」两段式设计，确保瞬时 `OpenClipboard` 占锁或控制流拥塞不会污染基线。
#[derive(Debug, Default)]
struct ClipboardSyncTracker {
    last_synced_norm: Option<String>,
}

impl ClipboardSyncTracker {
    fn is_valid(text: &str) -> bool {
        !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
    }

    /// 判断从对端收到的文本是否应写入本机剪贴板（不提前修改基线）
    fn should_accept_remote(&self, text: &str) -> bool {
        if !Self::is_valid(text) {
            return false;
        }
        let norm = normalize_for_dedup(text);
        self.last_synced_norm.as_deref() != Some(norm.as_ref())
    }

    /// 判断本机读取到的新文本是否应推送给对端（不提前修改基线）
    fn should_accept_local(&self, text: &str) -> bool {
        if !Self::is_valid(text) {
            return false;
        }
        let norm = normalize_for_dedup(text);
        self.last_synced_norm.as_deref() != Some(norm.as_ref())
    }

    /// 实际写入系统剪贴板成功、成功入队发送、或仅吸收基线时提交
    fn commit(&mut self, text: &str) {
        if Self::is_valid(text) {
            self.last_synced_norm = Some(normalize_for_dedup(text).into_owned());
        }
    }

    /// 记录初始基线但不推送（被控端启动或只读模式时调用，避免覆盖对端剪贴板）
    fn seed_baseline(&mut self, text: &str) {
        self.commit(text);
    }
}

#[cfg(windows)]
fn clipboard_seq_num() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

enum ClipSignal {
    RemoteText(String),
    Poke,
    RefreshBaseline,
    Stop,
}

/// 活动会话的双向剪贴板同步句柄；Drop 时立即唤醒后台线程并优雅回收资源
pub struct ClipboardSyncHandle {
    outbound_enabled: Arc<AtomicBool>,
    signal_tx: Option<std_mpsc::Sender<ClipSignal>>,
    join: Option<JoinHandle<()>>,
}

impl ClipboardSyncHandle {
    /// 启动双向剪贴板同步线程：
    /// - `ctrl_out`: 向对端控制流发送 `ControlMsg::ClipboardText`
    /// - `push_initial`: `true`（非只读主控端）连接成功立即将本机现有剪贴板推给远端；`false`（被控端/只读主控端）仅记录基线
    /// - `outbound_enabled`: 是否允许把本机后续复制的文本推送给对端（只读模式为 `false`）
    pub fn start(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        outbound_enabled: bool,
        role: &'static str,
    ) -> Self {
        let outbound_flag = Arc::new(AtomicBool::new(outbound_enabled));
        let (signal_tx, signal_rx) = std_mpsc::channel::<ClipSignal>();

        let outbound_bg = outbound_flag.clone();
        let join = std::thread::Builder::new()
            .name(format!("my-remote-clip-{role}"))
            .spawn(move || {
                run_clipboard_loop(
                    ctrl_out,
                    signal_rx,
                    outbound_bg,
                    push_initial && outbound_enabled,
                    role,
                );
            })
            .ok();

        Self {
            outbound_enabled: outbound_flag,
            signal_tx: Some(signal_tx),
            join,
        }
    }

    /// 收到对端 `ControlMsg::ClipboardText` 时投递到剪贴板线程写入本机系统剪贴板
    pub fn apply_remote_text(&self, text: String) {
        if ClipboardSyncTracker::is_valid(&text) {
            if let Some(tx) = &self.signal_tx {
                let _ = tx.send(ClipSignal::RemoteText(text));
            }
        }
    }

    /// 立即触发一次本机剪贴板变更探测（例如主控端窗口重新获得焦点时，避免等待轮询间隔）
    pub fn trigger_immediate_sync(&self) {
        if self.outbound_enabled.load(Ordering::Relaxed) {
            if let Some(tx) = &self.signal_tx {
                let _ = tx.send(ClipSignal::Poke);
            }
        }
    }

    /// 动态切换出站剪贴板推送开关（例如 HUD 中途切换只读/控制模式）
    pub fn set_outbound_enabled(&self, enabled: bool) {
        let prev = self.outbound_enabled.swap(enabled, Ordering::AcqRel);
        if !prev && enabled {
            // 从只读切回控制前先吸收当前本机基线，避免把只读期间复制的私密内容突然推到远端
            if let Some(tx) = &self.signal_tx {
                let _ = tx.send(ClipSignal::RefreshBaseline);
            }
        }
    }
}

impl Drop for ClipboardSyncHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.signal_tx.take() {
            let _ = tx.send(ClipSignal::Stop);
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn read_text_with_retry(cb: &mut arboard::Clipboard) -> Option<String> {
    for attempt in 0..3 {
        match cb.get_text() {
            Ok(text) => return Some(text),
            Err(arboard::Error::ClipboardOccupied) if attempt < 2 => {
                std::thread::sleep(Duration::from_millis(12));
            }
            Err(_) => return None,
        }
    }
    None
}

fn write_text_with_retry(cb: &mut arboard::Clipboard, text: &str) -> bool {
    for attempt in 0..3 {
        match cb.set_text(text.to_string()) {
            Ok(()) => return true,
            Err(arboard::Error::ClipboardOccupied) if attempt < 2 => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                tracing::debug!("写入本机系统剪贴板失败（可能正被其他应用占用）: {e}");
                return false;
            }
        }
    }
    false
}

fn run_clipboard_loop(
    ctrl_out: tokio_mpsc::Sender<ControlMsg>,
    signal_rx: std_mpsc::Receiver<ClipSignal>,
    outbound_enabled: Arc<AtomicBool>,
    push_initial: bool,
    role: &'static str,
) {
    let mut cb = match arboard::Clipboard::new() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!("剪贴板同步未启用 ({role}): 无法初始化系统剪贴板: {e}");
            return;
        }
    };

    let mut tracker = ClipboardSyncTracker::default();
    let mut pending_local_retry = false;
    #[cfg(windows)]
    let mut last_seq = clipboard_seq_num();
    #[cfg(windows)]
    let mut zero_seq_warned = false;
    #[cfg(windows)]
    let mut last_zero_seq_read = Instant::now();

    // 初始化当前系统剪贴板基线（非只读主控端首次直推，被控端或只读模式仅记录基线）
    if let Some(initial) = read_text_with_retry(&mut cb) {
        if push_initial && outbound_enabled.load(Ordering::Relaxed) {
            if tracker.should_accept_local(&initial) {
                match ctrl_out.try_send(ControlMsg::ClipboardText(initial.clone())) {
                    Ok(()) => tracker.commit(&initial),
                    Err(TrySendError::Full(_)) => pending_local_retry = true,
                    Err(TrySendError::Closed(_)) => return,
                }
            }
        } else {
            tracker.seed_baseline(&initial);
        }
    }

    let poll_interval = Duration::from_millis(if cfg!(windows) { 120 } else { 250 });
    let mut last_poll = Instant::now();

    while !ctrl_out.is_closed() {
        let wait = poll_interval.saturating_sub(last_poll.elapsed());
        let mut latest_remote: Option<String> = None;
        let mut poked = false;
        let mut refresh_baseline = false;
        let mut should_stop = false;

        match signal_rx.recv_timeout(wait) {
            Ok(first) => {
                match first {
                    ClipSignal::RemoteText(t) => latest_remote = Some(t),
                    ClipSignal::Poke => poked = true,
                    ClipSignal::RefreshBaseline => refresh_baseline = true,
                    ClipSignal::Stop => should_stop = true,
                }
                // 合并队列中积压的信号，远端文本只保留最新一条避免旧文本覆盖新文本
                while let Ok(sig) = signal_rx.try_recv() {
                    match sig {
                        ClipSignal::RemoteText(t) => latest_remote = Some(t),
                        ClipSignal::Poke => poked = true,
                        ClipSignal::RefreshBaseline => refresh_baseline = true,
                        ClipSignal::Stop => should_stop = true,
                    }
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if should_stop {
            break;
        }

        // 1. 优先处理对端下发的剪贴板写入（写入成功后才提交基线与更新系统序号）
        if let Some(remote_text) = latest_remote {
            if tracker.should_accept_remote(&remote_text)
                && write_text_with_retry(&mut cb, &remote_text)
            {
                tracker.commit(&remote_text);
                pending_local_retry = false;
                #[cfg(windows)]
                {
                    last_seq = clipboard_seq_num();
                }
            }
        }

        // 2. 从只读切回控制时刷新当前本机基线，避免旧内容被误推出
        if refresh_baseline {
            if let Some(local_text) = read_text_with_retry(&mut cb) {
                tracker.seed_baseline(&local_text);
            }
            pending_local_retry = false;
            #[cfg(windows)]
            {
                last_seq = clipboard_seq_num();
            }
        }

        // 3. 检测本机剪贴板变更并推送给对端（若处于只读模式仅静默吸收基线，不发送到远端）
        if poked || pending_local_retry || last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();

            #[cfg(windows)]
            let should_read = {
                let seq = clipboard_seq_num();
                if seq == 0 {
                    if !zero_seq_warned {
                        zero_seq_warned = true;
                        tracing::warn!(
                            "GetClipboardSequenceNumber 返回 0 ({role})，当前窗口站可能缺少 WINSTA_ACCESSCLIPBOARD 权限，降级为低频轮询"
                        );
                    }
                    if poked
                        || pending_local_retry
                        || last_zero_seq_read.elapsed() >= Duration::from_secs(1)
                    {
                        last_zero_seq_read = Instant::now();
                        true
                    } else {
                        false
                    }
                } else if seq != last_seq {
                    last_seq = seq;
                    true
                } else {
                    poked || pending_local_retry
                }
            };
            #[cfg(not(windows))]
            let should_read = true;

            if should_read {
                if let Some(local_text) = read_text_with_retry(&mut cb) {
                    if !outbound_enabled.load(Ordering::Relaxed) {
                        tracker.seed_baseline(&local_text);
                        pending_local_retry = false;
                    } else if tracker.should_accept_local(&local_text) {
                        match ctrl_out.try_send(ControlMsg::ClipboardText(local_text.clone())) {
                            Ok(()) => {
                                tracker.commit(&local_text);
                                pending_local_retry = false;
                            }
                            Err(TrySendError::Full(_)) => {
                                // 控制流瞬时拥塞：保留基线不变并在下一轮自动重试
                                pending_local_retry = true;
                            }
                            Err(TrySendError::Closed(_)) => break,
                        }
                    } else {
                        pending_local_retry = false;
                    }
                } else {
                    pending_local_retry = false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_prevents_echo_loop_and_enforces_limit() {
        let mut tracker = ClipboardSyncTracker::default();
        assert!(tracker.should_accept_local("hello remote"));
        tracker.commit("hello remote");
        // 重复相同内容不重发
        assert!(!tracker.should_accept_local("hello remote"));
        // 对端回传相同内容不重写
        assert!(!tracker.should_accept_remote("hello remote"));
        // 对端发来新内容允许写入，提交后本地再次读到该内容不回环发送
        assert!(tracker.should_accept_remote("from remote"));
        tracker.commit("from remote");
        assert!(!tracker.should_accept_local("from remote"));
        // 空文本与超限文本均被拦截
        assert!(!tracker.should_accept_local(""));
        assert!(!tracker.should_accept_remote(&"a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1)));
    }

    #[test]
    fn tracker_does_not_commit_before_io_succeeds() {
        let mut tracker = ClipboardSyncTracker::default();
        tracker.seed_baseline("old local");
        // 模拟远端下发但系统 OpenClipboard 占锁写入失败 -> 不调用 commit
        assert!(tracker.should_accept_remote("remote new"));
        // 再次收到同一条远端文本仍可重试写入，且旧本地文本不会被误当作新变更反推回远端
        assert!(tracker.should_accept_remote("remote new"));
        assert!(!tracker.should_accept_local("old local"));
    }

    #[test]
    fn tracker_normalizes_crlf_to_prevent_cross_os_bounce() {
        let mut tracker = ClipboardSyncTracker::default();
        assert!(tracker.should_accept_remote("line1\nline2\nline3"));
        tracker.commit("line1\nline2\nline3");
        // Windows 剪贴板历史/Office 自动将 LF 改为 CRLF 时，不触发二次回弹
        assert!(!tracker.should_accept_local("line1\r\nline2\r\nline3"));
        // 实质内容变化则正常同步
        assert!(tracker.should_accept_local("line1\r\nline2\r\nline4"));
    }

    #[test]
    fn seed_baseline_suppresses_initial_push() {
        let mut tracker = ClipboardSyncTracker::default();
        tracker.seed_baseline("existing host text");
        assert!(!tracker.should_accept_local("existing host text"));
        assert!(tracker.should_accept_local("newly copied on host"));
    }
}
