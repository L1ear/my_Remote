//! 跨平台双向全能剪贴板同步子系统 (`clipboard/`)
//!
//! 模块职责：
//! - `mod.rs`：公共类型、`ClipboardSyncHandle`（**非阻塞 `Drop`**，绝不在 Tokio 异步线程调用同步 `join()`）与零 `#[cfg]` 主循环编排；
//! - `sync_engine.rs`：文本 / 无损图片 / 本地文件防回环状态机；
//! - `staging.rs`：接收文件暂存目录生命周期、本地文件清单扫描与路径穿越防线；
//! - `stream_io.rs`：大容量图片/多文件双向分块异步收发管线（接收端磁盘 I/O 全量卸载至 `spawn_blocking`）；
//! - `dib_codec.rs`：纯 Rust Windows `CF_DIB` / `CF_DIBV5` 编解码器；
//! - `backend/`：平台后端抽象（Windows `HWND_MESSAGE` + `AddClipboardFormatListener` 事件唤醒 / macOS `NSPasteboard` / Linux `arboard`）。

mod backend;
#[cfg(any(windows, test))]
mod dib_codec;
mod staging;
mod stream_io;
mod sync_engine;

use anyhow::Result;
use backend::{create_platform_backend, LocalClipboardItem, WakeNotifier};
use my_remote_proto::ControlMsg;
use staging::is_staged_by_lucidesk;
pub use staging::{cleanup_stale_staging_dirs, resolve_staging_root_dir};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use stream_io::{run_bulk_receiver, run_bulk_sender, OutboundBulkJob};
use sync_engine::{
    canonical_rgba_sha256, local_file_list_fingerprint, BulkSyncTracker, ClipboardSyncTracker,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// 控制流单帧读取上限（1 MiB，兼容 512 KiB UTF-8 剪贴板文本与光标/显示器状态消息）
pub const CONTROL_MSG_MAX_BYTES: usize = 1024 * 1024;

/// 连接首帧允许自动推送的剪贴板图片上限（32 MiB 原始 RGBA，约 4K 截图）
const INITIAL_PUSH_MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Image,
    Files,
}

/// 供远控窗口悬浮 HUD 展示的轻量剪贴板流式传输进度快照
#[derive(Debug, Clone)]
pub struct ClipboardTransferProgress {
    pub transfer_id: u64,
    pub direction: TransferDirection,
    pub kind: TransferKind,
    pub label: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub completed: bool,
    pub error: Option<String>,
}

pub type ClipboardProgressCallback =
    Arc<dyn Fn(Option<ClipboardTransferProgress>) + Send + Sync + 'static>;

/// 一次性将文本写入本机剪贴板
pub fn copy_text_to_local_clipboard(text: &str) -> bool {
    backend::copy_text_once(text)
}

#[derive(Debug)]
pub(super) enum ClipSignal {
    RemoteText(String),
    RemoteImage {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        sha256: [u8; 32],
    },
    RemoteFiles {
        top_paths: Vec<PathBuf>,
    },
    Poke,
    RefreshBaseline,
    Stop,
}

/// 活动会话的双向全能剪贴板同步句柄。
///
/// 关键约束：`Drop` 仅投递停止信号并立即唤醒后台线程，绝不在 Tokio 异步工作线程上同步 `join()`；
/// 需要确定性等待线程退出的收尾阶段（如 `host_session` 会话关闭）可调用 `shutdown_and_join().await`。
pub struct ClipboardSyncHandle {
    role: &'static str,
    staging_root: PathBuf,
    outbound_enabled: Arc<AtomicBool>,
    outbound_epoch: Arc<AtomicU64>,
    signal_tx: Mutex<Option<std_mpsc::Sender<ClipSignal>>>,
    wake: WakeNotifier,
    bulk_rx: Mutex<Option<tokio_mpsc::Receiver<OutboundBulkJob>>>,
    progress_cb: Option<ClipboardProgressCallback>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl ClipboardSyncHandle {
    pub fn start(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        outbound_enabled: bool,
        role: &'static str,
    ) -> Self {
        Self::start_with_progress(ctrl_out, push_initial, outbound_enabled, role, None)
    }

    pub fn start_with_progress(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        outbound_enabled: bool,
        role: &'static str,
        progress_cb: Option<ClipboardProgressCallback>,
    ) -> Self {
        let staging_root = resolve_staging_root_dir();
        let outbound_flag = Arc::new(AtomicBool::new(outbound_enabled));
        let outbound_epoch = Arc::new(AtomicU64::new(0));
        let (signal_tx, signal_rx) = std_mpsc::channel::<ClipSignal>();
        let (bulk_tx, bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let wake = WakeNotifier::new();

        let outbound_bg = outbound_flag.clone();
        let epoch_bg = outbound_epoch.clone();
        let staging_bg = staging_root.clone();
        let wake_bg = wake.clone();
        let join = std::thread::Builder::new()
            .name(format!("my-remote-clip-{role}"))
            .spawn(move || {
                run_clipboard_loop(
                    ctrl_out,
                    bulk_tx,
                    signal_rx,
                    wake_bg,
                    outbound_bg,
                    epoch_bg,
                    staging_bg,
                    push_initial && outbound_enabled,
                    role,
                );
            })
            .ok();

        Self {
            role,
            staging_root,
            outbound_enabled: outbound_flag,
            outbound_epoch,
            signal_tx: Mutex::new(Some(signal_tx)),
            wake,
            bulk_rx: Mutex::new(Some(bulk_rx)),
            progress_cb,
            join: Mutex::new(join),
        }
    }

    fn send_signal(&self, sig: ClipSignal) {
        if let Ok(guard) = self.signal_tx.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(sig);
            }
        }
        self.wake.wake();
    }

    /// 收到对端 `ControlMsg::ClipboardText` 时写入本机系统剪贴板
    pub fn apply_remote_text(&self, text: String) {
        if ClipboardSyncTracker::is_valid(&text) {
            self.send_signal(ClipSignal::RemoteText(text));
        }
    }

    pub(super) fn apply_remote_image(
        &self,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        sha256: [u8; 32],
    ) {
        self.send_signal(ClipSignal::RemoteImage {
            width,
            height,
            rgba,
            sha256,
        });
    }

    pub(super) fn apply_remote_files(&self, top_paths: Vec<PathBuf>) {
        if !top_paths.is_empty() {
            self.send_signal(ClipSignal::RemoteFiles { top_paths });
        }
    }

    /// 立即触发一次本机剪贴板变更探测（如远控窗口重新聚焦时）
    pub fn trigger_immediate_sync(&self) {
        if self.outbound_enabled.load(Ordering::Relaxed) {
            self.send_signal(ClipSignal::Poke);
        }
    }

    /// 动态切换出站剪贴板推送开关（如 HUD 切换只读/控制模式）
    pub fn set_outbound_enabled(&self, enabled: bool) {
        let prev = self.outbound_enabled.swap(enabled, Ordering::AcqRel);
        if prev && !enabled {
            self.outbound_epoch.fetch_add(1, Ordering::AcqRel);
        } else if !prev && enabled {
            self.send_signal(ClipSignal::RefreshBaseline);
        }
    }

    pub(super) fn emit_progress(&self, progress: Option<ClipboardTransferProgress>) {
        if let Some(cb) = &self.progress_cb {
            cb(progress);
        }
    }

    /// 异步向后台线程投递停止信号并在阻塞线程池内限时等待退出，绝不阻塞 Tokio 异步线程。
    pub async fn shutdown_and_join(&self) {
        self.signal_stop_nonblocking();
        let handle = self
            .join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(j) = handle {
            let _ = tokio::time::timeout(
                Duration::from_millis(400),
                tokio::task::spawn_blocking(move || {
                    let _ = j.join();
                }),
            )
            .await;
        }
    }

    fn signal_stop_nonblocking(&self) {
        self.outbound_epoch.fetch_add(1, Ordering::AcqRel);
        if let Some(tx) = self
            .signal_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(ClipSignal::Stop);
        }
        self.wake.wake();
    }

    /// 驱动双向剪贴板大容量异步数据流的图片与多文件分块并发收发
    pub async fn drive_bulk_io<W, R>(self: Arc<Self>, writer: W, reader: R) -> Result<()>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let role = self.role;
        let bulk_rx = self
            .bulk_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let send_self = self.clone();
        let recv_self = self.clone();

        let send_fut = async move {
            if let Some(rx) = bulk_rx {
                run_bulk_sender(send_self, writer, rx).await
            } else {
                Ok(())
            }
        };
        let recv_fut = run_bulk_receiver(recv_self, reader);

        tokio::select! {
            res = send_fut => {
                match &res {
                    Ok(()) => tracing::info!("剪贴板大文件流发送协程正常结束 ({role})"),
                    Err(e) => tracing::warn!("剪贴板大文件流发送协程异常退出 ({role}): {e:#}"),
                }
                res
            }
            res = recv_fut => {
                match &res {
                    Ok(()) => tracing::info!("剪贴板大文件流接收协程正常结束 ({role})"),
                    Err(e) => tracing::warn!("剪贴板大文件流接收协程异常退出 ({role}): {e:#}"),
                }
                res
            }
        }
    }
}

impl Drop for ClipboardSyncHandle {
    fn drop(&mut self) {
        // 非阻塞关闭：发送停止信号并唤醒事件等待器，不阻塞可能正处 Tokio 异步执行器的调用方
        self.signal_stop_nonblocking();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_clipboard_loop(
    ctrl_out: tokio_mpsc::Sender<ControlMsg>,
    bulk_tx: tokio_mpsc::Sender<OutboundBulkJob>,
    signal_rx: std_mpsc::Receiver<ClipSignal>,
    wake: WakeNotifier,
    outbound_enabled: Arc<AtomicBool>,
    outbound_epoch: Arc<AtomicU64>,
    staging_root: PathBuf,
    push_initial: bool,
    role: &'static str,
) {
    let mut cb = match create_platform_backend(role, wake) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("剪贴板同步未启用 ({role}): 无法初始化系统剪贴板: {e:#}");
            return;
        }
    };

    let mut text_tracker = ClipboardSyncTracker::default();
    let mut bulk_tracker = BulkSyncTracker::default();
    let mut pending_local_retry = false;
    let mut pending_os_change = false;
    let mut occupied_retry_budget: u8 = 0;
    let mut bulk_closed_warned = false;

    match cb.read_with_retry() {
        LocalClipboardItem::Text(initial) => {
            if push_initial && outbound_enabled.load(Ordering::Relaxed) {
                if text_tracker.should_accept_local_with_change(&initial, false) {
                    match ctrl_out.try_send(ControlMsg::ClipboardText(initial.clone())) {
                        Ok(()) => text_tracker.commit(&initial),
                        Err(TrySendError::Full(_)) => pending_local_retry = true,
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
            } else {
                text_tracker.seed_baseline(&initial);
            }
        }
        LocalClipboardItem::Image {
            width,
            height,
            rgba,
        } => {
            let sha = canonical_rgba_sha256(width, height, &rgba);
            if push_initial
                && outbound_enabled.load(Ordering::Relaxed)
                && rgba.len() <= INITIAL_PUSH_MAX_IMAGE_BYTES
            {
                let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                let now = Instant::now();
                let raw_kib = rgba.len() / 1024;
                match bulk_tx.try_send(OutboundBulkJob::Image {
                    epoch: ep,
                    width,
                    height,
                    rgba,
                    sha256: sha,
                }) {
                    Ok(()) => {
                        tracing::info!(
                            "建连同步本机剪贴板图片 ({role})，已提交流式发送: {width}×{height} ({raw_kib} KiB RGBA)"
                        );
                        bulk_tracker.commit_local_image(sha, now);
                    }
                    Err(TrySendError::Full(_)) => {
                        pending_local_retry = true;
                    }
                    Err(TrySendError::Closed(_)) => {
                        if !bulk_closed_warned {
                            bulk_closed_warned = true;
                            tracing::warn!(
                                "剪贴板大文件流发送通道已关闭 ({role})，初始剪贴板图片无法推送"
                            );
                        }
                        bulk_tracker.seed_baseline_image(sha);
                    }
                }
            } else {
                bulk_tracker.seed_baseline_image(sha);
            }
        }
        LocalClipboardItem::Files(files) => {
            if !is_staged_by_lucidesk(&files, &staging_root) {
                if let Some(fp) = local_file_list_fingerprint(&files) {
                    bulk_tracker.seed_baseline_files(fp);
                }
            }
        }
        LocalClipboardItem::Empty | LocalClipboardItem::Occupied => {}
    }

    let poll_interval = cb.poll_interval();
    let mut last_poll = Instant::now();

    while !ctrl_out.is_closed() {
        let wait = if pending_local_retry {
            Duration::from_millis(60)
        } else {
            poll_interval.saturating_sub(last_poll.elapsed())
        };
        let batch = cb.wait_for_signal(&signal_rx, wait);
        if batch.should_stop || batch.disconnected {
            break;
        }

        // 1. 优先应用对端下发的最新剪贴板内容
        if let Some(remote_sig) = batch.latest_remote_item {
            match remote_sig {
                ClipSignal::RemoteText(remote_text) => {
                    if text_tracker.should_accept_remote(&remote_text)
                        && cb.write_text_with_retry(&remote_text)
                    {
                        text_tracker.commit(&remote_text);
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        cb.sync_os_change_baseline();
                    }
                }
                ClipSignal::RemoteImage {
                    width,
                    height,
                    rgba,
                    sha256,
                } => {
                    if bulk_tracker.should_accept_remote_image(&sha256)
                        && cb.write_image_with_retry(width, height, &rgba)
                    {
                        tracing::info!(
                            "已将对端图片剪贴板写入本机 ({role}): {width}×{height}"
                        );
                        let rb_sha = cb.readback_image_sha256();
                        bulk_tracker.commit_remote_image(sha256, rb_sha, Instant::now());
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        cb.sync_os_change_baseline();
                    }
                }
                ClipSignal::RemoteFiles { top_paths } => {
                    if cb.write_files_with_retry(&top_paths) {
                        tracing::info!(
                            "已将对端文件剪贴板写入本机 ({role}): {} 项",
                            top_paths.len()
                        );
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        cb.sync_os_change_baseline();
                    }
                }
                _ => {}
            }
        }

        // 2. 从只读切回控制时吸收本机当前剪贴板基线
        if batch.refresh_baseline {
            match cb.read_with_retry() {
                LocalClipboardItem::Text(t) => {
                    text_tracker.seed_baseline(&t);
                    bulk_tracker.clear_local_files();
                    bulk_tracker.clear_image();
                }
                LocalClipboardItem::Image {
                    width,
                    height,
                    rgba,
                } => {
                    bulk_tracker.seed_baseline_image(canonical_rgba_sha256(width, height, &rgba));
                    text_tracker.clear();
                    bulk_tracker.clear_local_files();
                }
                LocalClipboardItem::Files(files) => {
                    if !is_staged_by_lucidesk(&files, &staging_root) {
                        if let Some(fp) = local_file_list_fingerprint(&files) {
                            bulk_tracker.seed_baseline_files(fp);
                            text_tracker.clear();
                            bulk_tracker.clear_image();
                        }
                    }
                }
                LocalClipboardItem::Empty => {
                    text_tracker.clear();
                    bulk_tracker.clear_local_files();
                    bulk_tracker.clear_image();
                }
                LocalClipboardItem::Occupied => {}
            }
            pending_local_retry = false;
            pending_os_change = false;
            occupied_retry_budget = 0;
            cb.sync_os_change_baseline();
        }

        // 3. 探测本机剪贴板变更并分发至 Stream 0（文本）或剪贴板大文件流（图片/多文件）
        if batch.os_clipboard_event
            || batch.poked
            || pending_local_retry
            || last_poll.elapsed() >= poll_interval
        {
            last_poll = Instant::now();
            let decision = cb.check_os_change(
                batch.poked || pending_local_retry,
                batch.os_clipboard_event,
            );
            if decision.os_changed {
                pending_os_change = true;
                occupied_retry_budget = 15;
            }

            if decision.should_read {
                let allow_out = outbound_enabled.load(Ordering::Relaxed);
                let os_changed = pending_os_change;
                let now = Instant::now();
                match cb.read_with_retry() {
                    LocalClipboardItem::Occupied => {
                        if occupied_retry_budget > 0 {
                            occupied_retry_budget -= 1;
                            pending_local_retry = true;
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Files(files) => {
                        occupied_retry_budget = 0;
                        if is_staged_by_lucidesk(&files, &staging_root) {
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if let Some(fp) = local_file_list_fingerprint(&files) {
                            if !allow_out {
                                bulk_tracker.seed_baseline_files(fp);
                                bulk_tracker.clear_image();
                                text_tracker.clear();
                                pending_local_retry = false;
                                pending_os_change = false;
                            } else if bulk_tracker.should_send_local_files(&fp, os_changed, now) {
                                let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                let count = files.len();
                                match bulk_tx.try_send(OutboundBulkJob::Files {
                                    epoch: ep,
                                    roots: files,
                                }) {
                                    Ok(()) => {
                                        tracing::info!(
                                            "检测到本机复制文件 ({role})，已提交流式发送: {count} 项"
                                        );
                                        bulk_tracker.commit_local_files(fp, now);
                                        bulk_tracker.clear_image();
                                        text_tracker.clear();
                                        pending_local_retry = false;
                                        pending_os_change = false;
                                    }
                                    Err(TrySendError::Full(_)) => {
                                        pending_local_retry = true;
                                    }
                                    Err(TrySendError::Closed(_)) => {
                                        if !bulk_closed_warned {
                                            bulk_closed_warned = true;
                                            tracing::warn!(
                                                "剪贴板大文件流发送通道已关闭 ({role})，无法推送本机复制的 {count} 个文件"
                                            );
                                        }
                                        bulk_tracker.seed_baseline_files(fp);
                                        pending_local_retry = false;
                                        pending_os_change = false;
                                    }
                                }
                            } else {
                                pending_local_retry = false;
                                pending_os_change = false;
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Image {
                        width,
                        height,
                        rgba,
                    } => {
                        occupied_retry_budget = 0;
                        let sha = canonical_rgba_sha256(width, height, &rgba);
                        if !allow_out {
                            bulk_tracker.seed_baseline_image(sha);
                            bulk_tracker.clear_local_files();
                            text_tracker.clear();
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if bulk_tracker.should_send_local_image(&sha, os_changed, now) {
                            let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                            let raw_kib = rgba.len() / 1024;
                            match bulk_tx.try_send(OutboundBulkJob::Image {
                                epoch: ep,
                                width,
                                height,
                                rgba,
                                sha256: sha,
                            }) {
                                Ok(()) => {
                                    tracing::info!(
                                        "检测到本机复制图片 ({role})，已提交流式发送: {width}×{height} ({raw_kib} KiB RGBA)"
                                    );
                                    bulk_tracker.commit_local_image(sha, now);
                                    text_tracker.clear();
                                    bulk_tracker.clear_local_files();
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                                Err(TrySendError::Full(_)) => {
                                    pending_local_retry = true;
                                }
                                Err(TrySendError::Closed(_)) => {
                                    if !bulk_closed_warned {
                                        bulk_closed_warned = true;
                                        tracing::warn!(
                                            "剪贴板大文件流发送通道已关闭 ({role})，无法推送本机复制的图片 {width}×{height}"
                                        );
                                    }
                                    bulk_tracker.seed_baseline_image(sha);
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Text(local_text) => {
                        occupied_retry_budget = 0;
                        if !allow_out {
                            text_tracker.seed_baseline(&local_text);
                            bulk_tracker.clear_local_files();
                            bulk_tracker.clear_image();
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if text_tracker
                            .should_accept_local_with_change(&local_text, os_changed)
                        {
                            outbound_epoch.fetch_add(1, Ordering::AcqRel);
                            match ctrl_out.try_send(ControlMsg::ClipboardText(local_text.clone())) {
                                Ok(()) => {
                                    text_tracker.commit(&local_text);
                                    bulk_tracker.clear_local_files();
                                    bulk_tracker.clear_image();
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                                Err(TrySendError::Full(_)) => {
                                    pending_local_retry = true;
                                }
                                Err(TrySendError::Closed(_)) => break,
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Empty => {
                        occupied_retry_budget = 0;
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_handle_drop_is_strictly_non_blocking() {
        let (sig_tx, sig_rx) = std_mpsc::channel::<ClipSignal>();
        let slow_thread = std::thread::spawn(move || {
            let sig = sig_rx.recv_timeout(Duration::from_secs(2));
            assert!(matches!(sig, Ok(ClipSignal::Stop)));
            // 故意模拟缓慢退出的系统剪贴板调用，验证 Drop 绝不阻塞调用线程
            std::thread::sleep(Duration::from_millis(250));
        });
        let handle = ClipboardSyncHandle {
            role: "drop-test",
            staging_root: std::env::temp_dir(),
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(0)),
            signal_tx: Mutex::new(Some(sig_tx)),
            wake: WakeNotifier::new(),
            bulk_rx: Mutex::new(None),
            progress_cb: None,
            join: Mutex::new(Some(slow_thread)),
        };

        let started = Instant::now();
        drop(handle);
        assert!(
            started.elapsed() < Duration::from_millis(80),
            "ClipboardSyncHandle::drop must never block on thread join (took {:?})",
            started.elapsed()
        );
    }
}
