//! 被控端独占会话槽位管理器：支持查询当前主控端身份、一键断开对方与抢占接管（Takeover）。

use super::lock_unpoisoned;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::{oneshot, Mutex as AsyncMutex, Notify};
use tokio::time::timeout;

/// 等待旧会话完成优雅清理（释放 DXGI / VDD / 隐私罩 / 音频静音还原）的最大抢占等待时长
const TAKEOVER_WAIT_TIMEOUT: Duration = Duration::from_millis(3_500);

#[derive(Debug, Clone)]
pub(super) struct KickNotice {
    pub by_client: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub(super) struct SlotBusyError {
    pub occupied_by: String,
}

struct ActiveSlotEntry {
    id: u64,
    client_name: String,
    #[allow(dead_code)]
    peer_addr: SocketAddr,
    kick_tx: Option<oneshot::Sender<KickNotice>>,
    done: Arc<Notify>,
}

/// 替代原 `Semaphore(1)` 的结构化会话槽：
/// - 实时记录当前占用该被控端的主控端名称（供壁纸预览 `InSession` 与抢占弹窗展示）；
/// - 支持 `force_takeover = true` 优雅踢出旧会话并等待其确定性清理完成后无缝接管；
/// - 支持外部独立指令（`HostControlAction::DisconnectActiveController` 或本机 GUI 断开按钮）仅断开当前主控端。
pub struct HostSessionSlot {
    next_id: AtomicU64,
    inner: AsyncMutex<Option<ActiveSlotEntry>>,
    active_name: StdMutex<Option<String>>,
}

impl Default for HostSessionSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl HostSessionSlot {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            inner: AsyncMutex::new(None),
            active_name: StdMutex::new(None),
        }
    }

    /// 无阻塞读取当前正在控制本机的主控端名称（若空闲则返回 `None`）
    pub fn active_client_name(&self) -> Option<String> {
        lock_unpoisoned(&self.active_name).clone()
    }

    /// 尝试占用被控端会话槽：
    /// - 空闲时直接成功；
    /// - 被占用且 `force_takeover == false` 时立即返回 `Err(SlotBusyError { occupied_by })`；
    /// - 被占用且 `force_takeover == true` 时向旧会话发送 `KickNotice`、等待旧会话释放槽位后接管。
    pub(super) async fn acquire(
        self: &Arc<Self>,
        client_name: String,
        peer_addr: SocketAddr,
        force_takeover: bool,
    ) -> std::result::Result<(HostSlotGuard, oneshot::Receiver<KickNotice>), SlotBusyError> {
        for attempt in 0..2 {
            let wait_for_old = {
                let mut guard = self.inner.lock().await;
                if let Some(active) = guard.as_mut() {
                    if !force_takeover {
                        return Err(SlotBusyError {
                            occupied_by: active.client_name.clone(),
                        });
                    }
                    let kicked_name = active.client_name.clone();
                    let done = Arc::clone(&active.done);
                    if let Some(tx) = active.kick_tx.take() {
                        let _ = tx.send(KickNotice {
                            by_client: client_name.clone(),
                            reason: format!("设备「{client_name}」已接管当前远控会话"),
                        });
                    }
                    tracing::info!(
                        "收到来自 {} ({}) 的接管请求，正在优雅断开原主控端「{}」(attempt={})",
                        client_name,
                        peer_addr,
                        kicked_name,
                        attempt + 1
                    );
                    Some((kicked_name, done))
                } else {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    let (kick_tx, kick_rx) = oneshot::channel();
                    let done = Arc::new(Notify::new());
                    *guard = Some(ActiveSlotEntry {
                        id,
                        client_name: client_name.clone(),
                        peer_addr,
                        kick_tx: Some(kick_tx),
                        done: Arc::clone(&done),
                    });
                    *lock_unpoisoned(&self.active_name) = Some(client_name);
                    return Ok((
                        HostSlotGuard {
                            slot: Arc::clone(self),
                            id,
                            done,
                        },
                        kick_rx,
                    ));
                }
            };

            if let Some((kicked_name, done)) = wait_for_old {
                if timeout(TAKEOVER_WAIT_TIMEOUT, done.notified())
                    .await
                    .is_err()
                {
                    tracing::warn!(
                        "等待原主控端「{}」释放会话槽超时 ({}ms)",
                        kicked_name,
                        TAKEOVER_WAIT_TIMEOUT.as_millis()
                    );
                }
            }
        }

        let occupied = self
            .active_client_name()
            .unwrap_or_else(|| "其他设备".to_string());
        Err(SlotBusyError {
            occupied_by: occupied,
        })
    }

    /// 主动断开当前正在远控本机的主控端，返回被断开的设备名称（若当前空闲则返回 `None`）。
    pub async fn kick_active(&self, by_client: String, reason: String) -> Option<String> {
        let pending = {
            let mut guard = self.inner.lock().await;
            let active = guard.as_mut()?;
            let name = active.client_name.clone();
            let done = Arc::clone(&active.done);
            if let Some(tx) = active.kick_tx.take() {
                let _ = tx.send(KickNotice { by_client, reason });
            }
            (name, done)
        };
        let (kicked_name, done) = pending;
        let _ = timeout(TAKEOVER_WAIT_TIMEOUT, done.notified()).await;
        Some(kicked_name)
    }

    fn release_sync(&self, id: u64, done: &Notify) {
        if let Ok(mut guard) = self.inner.try_lock() {
            if guard.as_ref().is_some_and(|e| e.id == id) {
                *guard = None;
                *lock_unpoisoned(&self.active_name) = None;
                done.notify_waiters();
            }
            return;
        }
        // 极端并发下无法 try_lock：退回异步释放任务确保绝不死锁
        let slot_name = self.active_name.lock();
        drop(slot_name);
        done.notify_waiters();
    }
}

pub(super) struct HostSlotGuard {
    slot: Arc<HostSessionSlot>,
    id: u64,
    done: Arc<Notify>,
}

impl HostSlotGuard {
    /// 异步确定性释放槽位（在会话全部清理完成后调用，比 Drop 更可靠）
    pub(super) async fn release(self) {
        let mut guard = self.slot.inner.lock().await;
        if guard.as_ref().is_some_and(|e| e.id == self.id) {
            *guard = None;
            *lock_unpoisoned(&self.slot.active_name) = None;
        }
        self.done.notify_waiters();
        drop(guard);
        // 抑制 Drop 重复操作
        std::mem::forget(self);
    }
}

impl Drop for HostSlotGuard {
    fn drop(&mut self) {
        self.slot.release_sync(self.id, &self.done);
    }
}

/// 暴露给引擎侧控制本地被控端会话的轻量句柄（用于本机点击「断开远控」）
#[derive(Clone)]
pub struct HostServerControl {
    slot: Arc<HostSessionSlot>,
}

impl HostServerControl {
    pub(super) fn new(slot: Arc<HostSessionSlot>) -> Self {
        Self { slot }
    }

    pub async fn disconnect_active(&self, by_client: String, reason: String) -> Option<String> {
        self.slot.kick_active(by_client, reason).await
    }
}
