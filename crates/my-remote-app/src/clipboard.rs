//! 跨平台双向文本剪贴板同步（接入 `ControlMsg::ClipboardText`）
//!
//! 设计要点：
//! - 每个活动会话独占一条轻量后台线程并复用单个 `arboard::Clipboard` 实例（保证 Linux X11 Selection 持有不丢失）；
//! - Windows 下优先通过零开销 `GetClipboardSequenceNumber()` 探测变更，空闲时绝不频繁 `OpenClipboard` 干扰 Office/IDE；
//! - 通过 `ClipboardSyncTracker` 严格去重并记录本端写入后的序号，彻底杜绝双向无限回环；
//! - 主控端支持会话建立首帧推送与窗口重新聚焦 (`Focused(true)`) 瞬时同步，确保切回远控窗口立刻 `Ctrl+V` 可用。

use my_remote_proto::ControlMsg;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;

/// 单次同步的文本剪贴板上限（512 KiB，防止超大文本阻塞控制流）
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 512 * 1024;

/// 控制流单帧读取上限（1 MiB，兼容 512 KiB UTF-8 剪贴板文本与光标/显示器状态消息）
pub const CONTROL_MSG_MAX_BYTES: usize = 1024 * 1024;

/// 纯逻辑防回环状态机（独立拆分以便跨平台无头 CI 单元测试）
#[derive(Debug, Default)]
struct ClipboardSyncTracker {
    last_synced: Option<String>,
}

impl ClipboardSyncTracker {
    /// 判断从对端收到的文本是否应写入本机剪贴板；若允许则更新基线并返回 `true`
    fn accept_remote(&mut self, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return false;
        }
        if self.last_synced.as_deref() == Some(text) {
            return false;
        }
        self.last_synced = Some(text.to_string());
        true
    }

    /// 判断本机读取到的新文本是否应推送给对端；若变化且合法则更新基线并返回 `true`
    fn accept_local(&mut self, text: &str) -> bool {
        if text.is_empty() || text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return false;
        }
        if self.last_synced.as_deref() == Some(text) {
            return false;
        }
        self.last_synced = Some(text.to_string());
        true
    }

    /// 记录初始基线但不推送（被控端启动时调用，避免连入瞬间反向覆盖主控端剪贴板）
    fn seed_baseline(&mut self, text: String) {
        if !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
            self.last_synced = Some(text);
        }
    }
}

#[cfg(windows)]
fn clipboard_seq_num() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

/// 活动会话的双向剪贴板同步句柄；Drop 时自动停止后台线程并回收资源
pub struct ClipboardSyncHandle {
    stop: Arc<AtomicBool>,
    poke: Arc<AtomicBool>,
    inbound_tx: std_mpsc::Sender<String>,
    join: Option<JoinHandle<()>>,
}

impl ClipboardSyncHandle {
    /// 启动双向剪贴板同步线程：
    /// - `ctrl_out`: 向对端控制流发送 `ControlMsg::ClipboardText`
    /// - `push_initial`: `true`（主控端）连接成功立即将本机现有剪贴板推给远端；`false`（被控端）仅记录基线，后续变更再同步
    pub fn start(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        role: &'static str,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let poke = Arc::new(AtomicBool::new(false));
        let (inbound_tx, inbound_rx) = std_mpsc::channel::<String>();

        let stop_bg = stop.clone();
        let poke_bg = poke.clone();
        let join = std::thread::Builder::new()
            .name(format!("my-remote-clip-{role}"))
            .spawn(move || {
                run_clipboard_loop(ctrl_out, inbound_rx, stop_bg, poke_bg, push_initial, role);
            })
            .ok();

        Self {
            stop,
            poke,
            inbound_tx,
            join,
        }
    }

    /// 收到对端 `ControlMsg::ClipboardText` 时投递到剪贴板线程写入本机系统剪贴板
    pub fn apply_remote_text(&self, text: String) {
        if !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES {
            let _ = self.inbound_tx.send(text);
        }
    }

    /// 立即触发一次本机剪贴板变更探测（例如主控端窗口重新获得焦点时，避免等待轮询间隔）
    pub fn trigger_immediate_sync(&self) {
        self.poke.store(true, Ordering::Release);
    }
}

impl Drop for ClipboardSyncHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn read_text_with_retry(cb: &mut arboard::Clipboard) -> Option<String> {
    for attempt in 0..3 {
        match cb.get_text() {
            Ok(text) => return Some(text),
            Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(12)),
            Err(_) => return None,
        }
    }
    None
}

fn write_text_with_retry(cb: &mut arboard::Clipboard, text: &str) -> bool {
    for attempt in 0..3 {
        match cb.set_text(text.to_string()) {
            Ok(()) => return true,
            Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(15)),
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
    inbound_rx: std_mpsc::Receiver<String>,
    stop: Arc<AtomicBool>,
    poke: Arc<AtomicBool>,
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
    #[cfg(windows)]
    let mut last_seq = clipboard_seq_num();

    // 初始化当前系统剪贴板基线（主控端可选首次直推，被控端仅记录基线）
    if let Some(initial) = read_text_with_retry(&mut cb) {
        if push_initial {
            if tracker.accept_local(&initial) {
                let _ = ctrl_out.try_send(ControlMsg::ClipboardText(initial));
            }
        } else {
            tracker.seed_baseline(initial);
        }
    }

    let poll_interval = Duration::from_millis(if cfg!(windows) { 120 } else { 250 });
    let mut last_poll = Instant::now();

    while !stop.load(Ordering::Relaxed) && !ctrl_out.is_closed() {
        // 1. 优先处理对端下发的剪贴板写入（只保留队列里最新一条，避免旧文本覆盖新文本）
        let mut latest_remote: Option<String> = None;
        while let Ok(text) = inbound_rx.try_recv() {
            latest_remote = Some(text);
        }
        if let Some(remote_text) = latest_remote {
            if tracker.accept_remote(&remote_text) && write_text_with_retry(&mut cb, &remote_text) {
                #[cfg(windows)]
                {
                    last_seq = clipboard_seq_num();
                }
            }
        }

        // 2. 检测本机剪贴板变更并推送给对端
        let poked = poke.swap(false, Ordering::AcqRel);
        if poked || last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();

            #[cfg(windows)]
            let should_read = {
                let seq = clipboard_seq_num();
                if seq != last_seq {
                    last_seq = seq;
                    true
                } else {
                    poked
                }
            };
            #[cfg(not(windows))]
            let should_read = true;

            if should_read {
                if let Some(local_text) = read_text_with_retry(&mut cb) {
                    if tracker.accept_local(&local_text) {
                        if ctrl_out
                            .try_send(ControlMsg::ClipboardText(local_text))
                            .is_err()
                        {
                            // 若控制流已关闭则退出；瞬时拥塞忽略本次
                            if ctrl_out.is_closed() {
                                break;
                            }
                        }
                    }
                }
            }
        }

        std::thread::sleep(Duration::from_millis(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_prevents_echo_loop_and_enforces_limit() {
        let mut tracker = ClipboardSyncTracker::default();
        assert!(tracker.accept_local("hello remote"));
        // 重复相同内容不重发
        assert!(!tracker.accept_local("hello remote"));
        // 对端回传相同内容不重写
        assert!(!tracker.accept_remote("hello remote"));
        // 对端发来新内容允许写入，且本地再次读到该内容时不回环发送
        assert!(tracker.accept_remote("from remote"));
        assert!(!tracker.accept_local("from remote"));
        // 空文本与超限文本均被拦截
        assert!(!tracker.accept_local(""));
        assert!(!tracker.accept_remote(&"a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1)));
    }

    #[test]
    fn seed_baseline_suppresses_initial_push() {
        let mut tracker = ClipboardSyncTracker::default();
        tracker.seed_baseline("existing host text".to_string());
        assert!(!tracker.accept_local("existing host text"));
        assert!(tracker.accept_local("newly copied on host"));
    }
}
