//! 被控端显示 / 虚拟屏 / DXGI / 断连收尾统一协调层 (`HostDisplayCoordinator`)
//!
//! 架构收口：
//! - **单一拥有者**：所有 `VirtualDisplayGuard`、CCD 物理拓扑快照与 `DisplaySessionController` 仅由本模块持有；
//! - **零全局 `AtomicUsize` 静态变量**：驱动重载、独占模式与自动兜底状态全部实例级隔离；
//! - **单向依赖无死锁**：`DxgiCapturer` 通过轻量的 [`CaptureDisplayCoordinator`] trait 与本模块通信，
//!   本模块从不回调采集线程，消除跨锁死锁可能。

pub mod backend;
pub mod state_machine;

#[cfg(test)]
mod tests;

pub use backend::PlatformDisplayBackend;
pub use state_machine::{
    BaseDisplayMode, DisplayBackend, DisplayModeState, DisplayOrchestrator, EnableExclusiveOutcome,
    UnlockRecoveryAction, VddGuardStatus,
};

use anyhow::Result;
use my_remote_proto::{RemoteDisplayState, RemoteVirtualDisplayState};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// 采集层 (`DxgiCapturer`) 与 `HostDisplayCoordinator` 之间的只读/协作桥接接口
///
/// 采集层不再私自持有 `VirtualDisplayGuard` 或读取全局 `AtomicUsize`，所有虚拟屏生命周期请求均经由此 trait 路由到单一状态机。
pub trait CaptureDisplayCoordinator: Send + Sync {
    fn is_auto_vdd_enabled(&self) -> bool;
    fn is_driver_reload_in_progress(&self) -> bool;
    fn is_closed(&self) -> bool;
    fn has_active_vdd_guard(&self) -> bool;
    fn is_auto_fallback_active(&self) -> bool;
    fn primary_guard_status(&self) -> Option<VddGuardStatus>;
    fn request_auto_fallback_vdd(&self, reason: &str) -> bool;
    fn on_enter_secure_desktop(&self);
    fn on_exit_secure_desktop(&self, fallback_size: (u32, u32)) -> UnlockRecoveryAction;
    fn handle_stale_vdd_guard(
        &self,
        continuous_no_output_ms: u64,
        since_secure_exit_ms: Option<u64>,
        confirmed_default_desktop: bool,
    ) -> bool;
    fn prune_dead_guards(&self) -> usize;
}

/// 线程安全会话级显示与虚拟屏单一权威协调器
pub struct HostDisplayCoordinator {
    inner: Mutex<DisplayOrchestrator<PlatformDisplayBackend>>,
    auto_vdd_enabled: bool,
    // 实例级快路径只读镜像（供 60fps 采集循环零锁查询，每次状态变更后在持锁状态下同步刷新）
    driver_reloading: AtomicBool,
    closed: AtomicBool,
    has_active_vdd_guard: AtomicBool,
    auto_fallback_active: AtomicBool,
    exclusive_active: AtomicBool,
}

impl HostDisplayCoordinator {
    pub fn new(auto_virtual_display: bool) -> Self {
        Self {
            inner: Mutex::new(DisplayOrchestrator::new(
                PlatformDisplayBackend::new(),
                auto_virtual_display,
            )),
            auto_vdd_enabled: auto_virtual_display,
            driver_reloading: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            has_active_vdd_guard: AtomicBool::new(false),
            auto_fallback_active: AtomicBool::new(false),
            exclusive_active: AtomicBool::new(false),
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, DisplayOrchestrator<PlatformDisplayBackend>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sync_fast_flags(&self, orch: &DisplayOrchestrator<PlatformDisplayBackend>) {
        self.driver_reloading
            .store(orch.is_reloading(), Ordering::Release);
        self.closed.store(orch.is_closed(), Ordering::Release);
        self.has_active_vdd_guard
            .store(orch.has_owned_guards(), Ordering::Release);
        self.auto_fallback_active
            .store(orch.is_auto_fallback(), Ordering::Release);
        self.exclusive_active
            .store(orch.is_exclusive(), Ordering::Release);
    }

    /// 获取传给 `DxgiCapturer::new_with_coordinator` 的协作桥接句柄
    pub fn capture_bridge(self: &Arc<Self>) -> Arc<dyn CaptureDisplayCoordinator> {
        Arc::clone(self) as Arc<dyn CaptureDisplayCoordinator>
    }

    /// 会话启动第一步（必须在创建 `DxgiCapturer` 之前调用）：
    /// 记录原始物理/虚拟屏身份，并在主机无物理屏/幽灵屏/第三方虚拟屏时立即挂载活 Parsec 虚拟屏。
    pub fn prepare_initial_display(&self, fallback_size: (u32, u32)) {
        let mut orch = self.lock_inner();
        orch.prepare_initial_display(fallback_size);
        self.sync_fast_flags(&orch);
    }

    pub fn state(&self) -> DisplayModeState {
        self.lock_inner().state()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn is_driver_reload_in_progress(&self) -> bool {
        self.driver_reloading.load(Ordering::Acquire)
    }

    pub fn is_exclusive(&self) -> bool {
        self.exclusive_active.load(Ordering::Acquire)
    }

    pub fn is_auto_fallback_active(&self) -> bool {
        self.auto_fallback_active.load(Ordering::Acquire)
    }

    pub fn is_installing(&self) -> bool {
        self.lock_inner().is_installing()
    }

    pub fn set_installing(&self, installing: bool, notice: Option<String>) {
        let mut orch = self.lock_inner();
        orch.set_installing(installing, notice);
        self.sync_fast_flags(&orch);
    }

    pub fn set_notice(&self, notice: Option<String>) {
        self.lock_inner().set_notice(notice);
    }

    pub fn has_deferred_exclusive(&self) -> bool {
        self.lock_inner().has_deferred_exclusive()
    }

    pub fn is_deferred_for_secure_desktop(&self) -> bool {
        self.lock_inner().is_deferred_for_secure_desktop()
    }

    pub fn take_deferred_exclusive(&self) -> Option<Option<(u32, u32)>> {
        let mut orch = self.lock_inner();
        let res = orch.take_deferred_exclusive();
        self.sync_fast_flags(&orch);
        res
    }

    pub fn reconcile_live_state(&self) -> bool {
        let mut orch = self.lock_inner();
        let changed = orch.reconcile_live_state();
        self.sync_fast_flags(&orch);
        changed
    }

    pub fn enable_exclusive(
        &self,
        preferred_size: Option<(u32, u32)>,
    ) -> Result<EnableExclusiveOutcome> {
        let mut orch = self.lock_inner();
        let res = orch.enable_exclusive(preferred_size);
        self.sync_fast_flags(&orch);
        res
    }

    pub fn add_extended(&self, preferred_size: Option<(u32, u32)>) -> Result<()> {
        let mut orch = self.lock_inner();
        let res = orch.add_extended(preferred_size);
        self.sync_fast_flags(&orch);
        res
    }

    pub fn remove_last_extended(&self) -> Result<()> {
        let mut orch = self.lock_inner();
        let res = orch.remove_last_extended();
        self.sync_fast_flags(&orch);
        res
    }

    pub fn disable_all(&self, force_for_shutdown: bool) -> Result<()> {
        let mut orch = self.lock_inner();
        let res = orch.disable_all(force_for_shutdown);
        self.sync_fast_flags(&orch);
        res
    }

    pub fn begin_driver_reload(&self) -> (bool, Option<(u32, u32)>) {
        let mut orch = self.lock_inner();
        let res = orch.begin_driver_reload();
        self.sync_fast_flags(&orch);
        res
    }

    pub fn finish_driver_reload(&self) {
        let mut orch = self.lock_inner();
        orch.finish_driver_reload();
        self.sync_fast_flags(&orch);
    }

    pub fn display_snapshot(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        self.lock_inner().display_snapshot(fallback_size)
    }

    pub fn apply_display_config(
        &self,
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
        fallback_size: (u32, u32),
    ) -> RemoteDisplayState {
        let mut orch = self.lock_inner();
        let snap = orch.apply_display_config(
            width,
            height,
            scale_percent,
            restore_on_disconnect,
            drag_wireframe,
            fallback_size,
        );
        self.sync_fast_flags(&orch);
        snap
    }

    pub fn restore_original_display(&self, fallback_size: (u32, u32)) -> RemoteDisplayState {
        let mut orch = self.lock_inner();
        let snap = orch.restore_original_display(fallback_size);
        self.sync_fast_flags(&orch);
        snap
    }

    pub fn vdd_snapshot(&self, primary_is_hdr: bool) -> RemoteVirtualDisplayState {
        self.lock_inner().vdd_snapshot(primary_is_hdr)
    }

    /// 确定性关闭栅栏（幂等）：必须在视频采集工作线程已彻底 `join` 后调用。
    pub fn teardown_for_shutdown(&self) {
        let mut orch = self.lock_inner();
        orch.teardown_for_shutdown();
        self.sync_fast_flags(&orch);
    }
}

impl CaptureDisplayCoordinator for HostDisplayCoordinator {
    fn is_auto_vdd_enabled(&self) -> bool {
        self.auto_vdd_enabled
    }

    fn is_driver_reload_in_progress(&self) -> bool {
        self.driver_reloading.load(Ordering::Acquire)
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn has_active_vdd_guard(&self) -> bool {
        self.has_active_vdd_guard.load(Ordering::Acquire)
    }

    fn is_auto_fallback_active(&self) -> bool {
        self.auto_fallback_active.load(Ordering::Acquire)
    }

    fn primary_guard_status(&self) -> Option<VddGuardStatus> {
        self.lock_inner().primary_guard_status()
    }

    fn request_auto_fallback_vdd(&self, reason: &str) -> bool {
        let mut orch = self.lock_inner();
        let ok = orch.request_auto_fallback_vdd(reason);
        self.sync_fast_flags(&orch);
        ok
    }

    fn on_enter_secure_desktop(&self) {
        let mut orch = self.lock_inner();
        orch.on_enter_secure_desktop();
        self.sync_fast_flags(&orch);
    }

    fn on_exit_secure_desktop(&self, fallback_size: (u32, u32)) -> UnlockRecoveryAction {
        let mut orch = self.lock_inner();
        let action = orch.on_exit_secure_desktop(fallback_size);
        self.sync_fast_flags(&orch);
        action
    }

    fn handle_stale_vdd_guard(
        &self,
        continuous_no_output_ms: u64,
        since_secure_exit_ms: Option<u64>,
        confirmed_default_desktop: bool,
    ) -> bool {
        let mut orch = self.lock_inner();
        let handled = orch.handle_stale_vdd_guard(
            continuous_no_output_ms,
            since_secure_exit_ms,
            confirmed_default_desktop,
        );
        self.sync_fast_flags(&orch);
        handled
    }

    fn prune_dead_guards(&self) -> usize {
        let mut orch = self.lock_inner();
        let pruned = orch.backend_mut().prune_dead_guards();
        if pruned > 0 && !orch.has_owned_guards() && !orch.is_closed() && !orch.is_reloading() {
            let _ = orch.reconcile_live_state();
        }
        self.sync_fast_flags(&orch);
        pruned
    }
}

impl Drop for HostDisplayCoordinator {
    fn drop(&mut self) {
        self.teardown_for_shutdown();
    }
}
